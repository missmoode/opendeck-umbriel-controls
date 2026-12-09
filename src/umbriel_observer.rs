use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use umbriel_ipc::{Client, Output, Result, ScreencastCommand, Window, Workspace};

pub type WorkspaceSnapshot = Arc<Vec<Workspace>>;
pub type WorkspaceUpdates = watch::Receiver<Option<WorkspaceSnapshot>>;

pub type WindowSnapshot = Arc<Vec<Window>>;
pub type WindowUpdates = watch::Receiver<Option<WindowSnapshot>>;

pub type OutputSnapshot = Arc<Vec<Output>>;
pub type OutputUpdates = watch::Receiver<Option<OutputSnapshot>>;

pub type ScreencastUpdates = watch::Receiver<Option<ScreencastCommand>>;
/// Outer None = disconnected; inner None = Umbriel's default keybinding context.
pub type SubmapUpdates = watch::Receiver<Option<Option<String>>>;
pub type SessionUpdates = watch::Receiver<u64>;

/// The observer reports availability changes, not every reconnect attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionState {
	Starting,
	Connected,
	Unavailable,
}

impl ConnectionState {
	fn transition(&mut self, next: Self) -> bool {
		if *self == next {
			return false;
		}
		*self = next;
		true
	}
}

/// One subscription for the whole plugin; separate channels per family.
pub struct UmbrielObserver {
	workspaces: WorkspaceUpdates,
	windows: WindowUpdates,
	outputs: OutputUpdates,
	screencast: ScreencastUpdates,
	submaps: SubmapUpdates,
	session: SessionUpdates,
}

impl UmbrielObserver {
	pub fn start() -> Self {
		let (ws_tx, workspaces) = watch::channel(None::<WorkspaceSnapshot>);
		let (win_tx, windows) = watch::channel(None::<WindowSnapshot>);
		let (out_tx, outputs) = watch::channel(None::<OutputSnapshot>);
		let (cast_tx, screencast) = watch::channel(None::<ScreencastCommand>);
		let (submap_tx, submaps) = watch::channel(None::<Option<String>>);
		let (session_tx, session) = watch::channel(0_u64);

		tokio::spawn(async move {
			let mut state = ConnectionState::Starting;
			loop {
				let result = match Client::from_environment() {
					Ok(client) => {
						observe(
							&client, &ws_tx, &win_tx, &out_tx, &cast_tx, &submap_tx, &mut state,
						)
						.await
					}
					Err(error) => Err(error),
				};

				let was_connected = state == ConnectionState::Connected;
				if state.transition(ConnectionState::Unavailable) {
					match result {
						Ok(()) => eprintln!("Umbriel Controls: IPC subscription closed (retrying)"),
						Err(error) if was_connected => {
							eprintln!("Umbriel Controls: IPC connection lost: {error} (retrying)")
						}
						Err(error) => {
							eprintln!("Umbriel Controls: IPC unavailable: {error} (retrying)")
						}
					}
				}

				// The old session's data must not masquerade as current data.
				ws_tx.send_replace(None);
				win_tx.send_replace(None);
				out_tx.send_replace(None);
				cast_tx.send_replace(None);
				submap_tx.send_replace(None);
				// A generation cannot be skipped even if receivers coalesce events.
				session_tx.send_modify(|generation| *generation = generation.wrapping_add(1));

				tokio::time::sleep(Duration::from_secs(2)).await;
			}
		});

		Self {
			workspaces,
			windows,
			outputs,
			screencast,
			submaps,
			session,
		}
	}

	pub fn workspaces(&self) -> WorkspaceUpdates {
		self.workspaces.clone()
	}

	pub fn windows(&self) -> WindowUpdates {
		self.windows.clone()
	}

	pub fn outputs(&self) -> OutputUpdates {
		self.outputs.clone()
	}

	pub fn screencast(&self) -> ScreencastUpdates {
		self.screencast.clone()
	}

	pub fn submaps(&self) -> SubmapUpdates {
		self.submaps.clone()
	}

	pub fn session(&self) -> SessionUpdates {
		self.session.clone()
	}
}

/// One connection attempt; parameterised by Client for fake-socket tests.
async fn observe(
	client: &Client,
	workspaces: &watch::Sender<Option<WorkspaceSnapshot>>,
	windows: &watch::Sender<Option<WindowSnapshot>>,
	outputs: &watch::Sender<Option<OutputSnapshot>>,
	screencast: &watch::Sender<Option<ScreencastCommand>>,
	submaps: &watch::Sender<Option<Option<String>>>,
	state: &mut ConnectionState,
) -> Result<()> {
	let mut subscription = client
		.subscribe(&["workspaces", "windows", "outputs", "screencast", "submap"])
		.await?;
	if state.transition(ConnectionState::Connected) {
		eprintln!("Umbriel Controls: IPC subscription connected");
	}

	while let Some(event) = subscription.next().await? {
		match event.event.as_str() {
			"workspaces" => {
				workspaces.send_replace(decode_event(&event.event, event.data).map(Arc::new));
			}
			"windows" => {
				publish_snapshot(windows, decode_event(&event.event, event.data));
			}
			"outputs" => {
				publish_snapshot(outputs, decode_event(&event.event, event.data));
			}
			"screencast" => {
				screencast.send_replace(decode_event(&event.event, event.data));
			}
			"submap" => {
				submaps.send_replace(decode_event(&event.event, event.data));
			}
			_ => {}
		}
	}

	Ok(())
}

// Geometry and other fields outside our typed snapshots need not wake renderers.
fn publish_snapshot<T: PartialEq>(
	sender: &watch::Sender<Option<Arc<Vec<T>>>>,
	snapshot: Option<Vec<T>>,
) {
	sender.send_if_modified(|current| {
		if current.as_deref() == snapshot.as_ref() {
			return false;
		}
		*current = snapshot.map(Arc::new);
		true
	});
}

// A bad payload invalidates only its own family, not the shared subscription.
fn decode_event<T: serde::de::DeserializeOwned>(event: &str, data: serde_json::Value) -> Option<T> {
	match serde_json::from_value(data) {
		Ok(value) => Some(value),
		Err(error) => {
			eprintln!("Umbriel Controls: invalid {event} event: {error}");
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{Value, json};
	use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
	use tokio::net::UnixListener;

	#[test]
	fn connection_state_only_reports_transitions() {
		let mut state = ConnectionState::Starting;
		assert!(state.transition(ConnectionState::Unavailable));
		assert!(!state.transition(ConnectionState::Unavailable));
		assert!(state.transition(ConnectionState::Connected));
		assert!(!state.transition(ConnectionState::Connected));
		assert!(state.transition(ConnectionState::Unavailable));
		assert!(!state.transition(ConnectionState::Unavailable));
	}

	#[tokio::test]
	async fn routes_all_families_to_separate_receivers() {
		let directory = tempfile::tempdir().unwrap();
		let socket = directory.path().join("umbriel.sock");
		let listener = UnixListener::bind(&socket).unwrap();

		let server = tokio::spawn(async move {
			let (stream, _) = listener.accept().await.unwrap();
			let mut peer = BufReader::new(stream);

			let mut request_line = String::new();
			peer.read_line(&mut request_line).await.unwrap();

			let request: Value = serde_json::from_str(&request_line).unwrap();

			// All five families must use the same subscription.
			assert_eq!(
				request["events"],
				json!(["workspaces", "windows", "outputs", "screencast", "submap"])
			);

			// A bad payload must not disconnect the other event families.
			let messages = format!(
				"{}\n{}\n{}\n{}\n{}\n{}\n",
				json!({"event": "workspaces", "data": null}),
				json!({
					"event": "workspaces",
					"data": [{
						"id": "ws-7",
						"name": "WEB",
						"named": true,
						"index": 2,
						"output": "DP-1",
						"active": true,
						"focused": true,
						"layout": "dwindle"
					}, {
						"id": "ws-8",
						"name": "MUSIC",
						"named": true,
						"index": null,
						"output": null,
						"active": false,
						"focused": false,
						"layout": "dwindle"
					}]
				}),
				json!({
					"event": "windows",
					"data": [{
						"id": "win-1",
						"app_id": "firefox",
						"workspace": "ws-7",
						"scratchpad": "",
						"active": true
					}]
				}),
				json!({
					"event": "outputs",
					"data": [{
						"name": "DP-1",
						"focused": true,
						"enabled": true
					}]
				}),
				json!({
					"event": "screencast",
					"data": {
						"serial": 13,
						"kind": "output",
						"output": "DP-1"
					}
				}),
				json!({"event": "submap", "data": "screenshots"})
			);

			peer.get_mut().write_all(messages.as_bytes()).await.unwrap();
		});

		// Five independent receivers, using the actual observer logic.
		let (ws_tx, ws_rx) = watch::channel(None::<WorkspaceSnapshot>);
		let (win_tx, win_rx) = watch::channel(None::<WindowSnapshot>);
		let (out_tx, out_rx) = watch::channel(None::<OutputSnapshot>);
		let (cast_tx, cast_rx) = watch::channel(None::<ScreencastCommand>);
		let (submap_tx, submap_rx) = watch::channel(None::<Option<String>>);
		let mut state = ConnectionState::Starting;

		observe(
			&Client::new(socket),
			&ws_tx,
			&win_tx,
			&out_tx,
			&cast_tx,
			&submap_tx,
			&mut state,
		)
		.await
		.unwrap();
		assert_eq!(state, ConnectionState::Connected);

		// Workspace/window relationship.
		let workspaces = ws_rx.borrow().clone().unwrap();
		let windows = win_rx.borrow().clone().unwrap();

		assert_eq!(windows[0].workspace, workspaces[0].id);
		assert!(windows[0].active);
		assert_eq!(workspaces[1].index, None);
		assert_eq!(workspaces[1].output, None);

		// Repeated decoded state must not wake renderers (e.g. geometry-only changes).
		let mut win_rx = win_rx;
		let _ = win_rx.borrow_and_update();
		publish_snapshot(&win_tx, Some(windows.as_ref().clone()));
		assert!(!win_rx.has_changed().unwrap());

		// Output snapshot.
		let outputs = out_rx.borrow().clone().unwrap();

		assert_eq!(outputs[0].name, "DP-1");
		assert!(outputs[0].focused);

		// Accepted screencast command.
		let screencast = cast_rx.borrow().clone().unwrap();

		assert_eq!(
			screencast,
			ScreencastCommand::Output {
				serial: 13,
				output: "DP-1".into(),
			}
		);

		assert_eq!(
			submap_rx.borrow().as_ref().and_then(Option::as_deref),
			Some("screenshots")
		);
		server.await.unwrap();
	}
}

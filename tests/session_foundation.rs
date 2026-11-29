//! Integration tests for the 0.6.1 Direct/Managed session foundation.
//!
//! These tests require a working systemd user manager and are skipped otherwise.
//! They start `/bin/sh -c 'sleep N'` through the real transient unit and the
//! session supervisor.

use std::fs;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use capydeck::model::{DirectManagedLaunch, GameEntry, GameSource, LaunchMethod};
use capydeck::paths::XdgPaths;
use capydeck::session_manager::{SessionManagerHandle, SessionState};
use capydeck::storage;

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn user_systemd_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn game_entry(desktop: std::path::PathBuf, seconds: u32) -> GameEntry {
    GameEntry {
        id: "test-game".into(),
        desktop_file: desktop,
        title_override: Some("Session Test".into()),
        desktop_name: Some("Session Test".into()),
        desktop_icon: None,
        cover: None,
        background: None,
        visible_to_profiles: None,
        hidden: false,
        sort_order: 1,
        managed: true,
        created_at_unix: 0,
        desktop_id: None,
        source: GameSource::ManagedDesktop,
        launch_method: LaunchMethod::DirectManaged,
        managed_launch: Some(DirectManagedLaunch {
            program: std::path::PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), format!("sleep {seconds}")],
            working_dir: Some(std::path::PathBuf::from("/tmp")),
            managed_root: None,
        }),
    }
}

struct TestSession {
    _tmp: tempfile::TempDir,
    paths: XdgPaths,
    manager: SessionManagerHandle,
    id: String,
    unit: Option<String>,
}

impl TestSession {
    fn start(seconds: u32) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let paths = XdgPaths::for_home(tmp.path());
        storage::ensure_directories(&paths).unwrap();
        let desktop = tmp.path().join("session-test.desktop");
        fs::write(
            &desktop,
            "[Desktop Entry]\nType=Application\nName=Session Test\nExec=/bin/true\nNoDisplay=true\n",
        )
        .unwrap();
        let supervisor = env!("CARGO_BIN_EXE_capydeck-session-supervisor");
        std::env::set_var("CAPYDECK_SUPERVISOR", supervisor);
        let (manager, warning) = SessionManagerHandle::new(paths.clone());
        assert!(warning.is_none(), "unexpected manager warning: {warning:?}");
        let game = game_entry(desktop, seconds);
        let id = manager
            .start_direct_managed(&game, "admin")
            .expect("managed session should start");
        let unit = wait_for_session(&manager, &id)
            .and_then(|session| session.systemd.map(|systemd| systemd.unit));
        Self {
            _tmp: tmp,
            paths,
            manager,
            id,
            unit,
        }
    }

    fn wait_for(&self, wanted: &[SessionState], seconds: u64) -> Option<SessionState> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if let Some(session) = self
                .manager
                .snapshot()
                .into_iter()
                .find(|session| session.id == self.id)
            {
                if wanted.contains(&session.state) {
                    return Some(session.state);
                }
            }
            thread::sleep(Duration::from_millis(150));
        }
        self.manager
            .snapshot()
            .into_iter()
            .find(|session| session.id == self.id)
            .map(|session| session.state)
    }

    fn session(&self) -> Option<capydeck::session_manager::GameSession> {
        self.manager
            .snapshot()
            .into_iter()
            .find(|session| session.id == self.id)
    }

    fn restart_manager(&mut self) {
        self.manager.shutdown();
        let (manager, warning) = SessionManagerHandle::new(self.paths.clone());
        assert!(warning.is_none(), "unexpected restart warning: {warning:?}");
        self.manager = manager;
    }
}

impl Drop for TestSession {
    fn drop(&mut self) {
        if let Some(session) = self.session() {
            if session.is_active() {
                let _ = self.manager.stop_session(&self.id);
                thread::sleep(Duration::from_millis(500));
            }
        }
        if let Some(unit) = &self.unit {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", "--no-block", unit])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        self.manager.shutdown();
    }
}

fn wait_for_session(
    manager: &SessionManagerHandle,
    id: &str,
) -> Option<capydeck::session_manager::GameSession> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(session) = manager
            .snapshot()
            .into_iter()
            .find(|session| session.id == id)
        {
            return Some(session);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn managed_session_reaches_ended_and_persists_sessions() {
    let _guard = TEST_LOCK.lock().unwrap();
    if !user_systemd_available() {
        eprintln!("systemd user manager nicht verfügbar – Session-Integrationstest übersprungen");
        return;
    }
    let mut session = TestSession::start(1);
    let state = session.wait_for(&[SessionState::Ended], 20);
    assert_eq!(state, Some(SessionState::Ended));
    session.manager.shutdown();
    assert!(session.paths.sessions_path().is_file());
    assert!(session.paths.shadow_timekeeping_path().is_file());
    let sessions = fs::read_to_string(session.paths.sessions_path()).unwrap();
    assert!(sessions.contains("test-game"));
}

#[test]
fn managed_session_stops_via_unit() {
    let _guard = TEST_LOCK.lock().unwrap();
    if !user_systemd_available() {
        eprintln!("systemd user manager nicht verfügbar – Session-Integrationstest übersprungen");
        return;
    }
    let session = TestSession::start(30);
    assert_eq!(
        session.wait_for(&[SessionState::RunningTracked], 15),
        Some(SessionState::RunningTracked)
    );
    session
        .manager
        .stop_session(&session.id)
        .expect("stop request should be accepted");
    assert_eq!(
        session.wait_for(&[SessionState::Ended, SessionState::StopUnconfirmed], 15),
        Some(SessionState::Ended)
    );
}

#[test]
fn supervisor_crash_becomes_tracking_lost_and_unit_can_be_stopped() {
    let _guard = TEST_LOCK.lock().unwrap();
    if !user_systemd_available() {
        eprintln!("systemd user manager nicht verfügbar – Session-Integrationstest übersprungen");
        return;
    }
    let session = TestSession::start(30);
    assert_eq!(
        session.wait_for(&[SessionState::RunningTracked], 15),
        Some(SessionState::RunningTracked)
    );
    let supervisor_pid = session
        .session()
        .and_then(|session| session.supervisor.map(|supervisor| supervisor.pid))
        .expect("supervisor pid should be known");
    assert!(supervisor_pid > 0);
    let kill_status = Command::new("kill")
        .args(["-KILL", &supervisor_pid.to_string()])
        .status()
        .expect("kill should start");
    assert!(kill_status.success());
    assert_eq!(
        session.wait_for(&[SessionState::TrackingLost], 15),
        Some(SessionState::TrackingLost)
    );
    // The systemd unit remains alive due to ExitType=cgroup; an explicit stop
    // must still end it.
    session
        .manager
        .stop_session(&session.id)
        .expect("stop request should be accepted");
    assert_eq!(
        session.wait_for(&[SessionState::Ended, SessionState::StopUnconfirmed], 15),
        Some(SessionState::Ended)
    );
}

#[test]
fn manager_reattaches_after_ui_restart() {
    let _guard = TEST_LOCK.lock().unwrap();
    if !user_systemd_available() {
        eprintln!("systemd user manager nicht verfügbar – Session-Integrationstest übersprungen");
        return;
    }
    let mut session = TestSession::start(30);
    assert_eq!(
        session.wait_for(&[SessionState::RunningTracked], 15),
        Some(SessionState::RunningTracked)
    );
    session.restart_manager();
    assert_eq!(
        session.wait_for(
            &[SessionState::RunningTracked, SessionState::TrackingLost],
            10
        ),
        Some(SessionState::RunningTracked)
    );
    session
        .manager
        .stop_session(&session.id)
        .expect("stop request should be accepted");
    assert_eq!(
        session.wait_for(&[SessionState::Ended, SessionState::StopUnconfirmed], 15),
        Some(SessionState::Ended)
    );
}

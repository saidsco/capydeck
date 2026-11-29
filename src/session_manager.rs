//! Game session lifecycle, persistence and the 0.6.1 Direct/Managed backend.
//!
//! The manager starts a transient systemd user service whose main process is
//! the CapyDeck session supervisor. The unit is the durable anchor
//! (`Type=exec`, `ExitType=cgroup`, `KillMode=control-group`); the supervisor
//! provides application-level events. This module never terminates a game on
//! its own. A stop is only sent after an explicit UI request.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};

use crate::logging::{log_error, log_info, log_warn};
use crate::model::{new_id, DirectManagedLaunch, GameEntry, LaunchMethod};
use crate::paths::XdgPaths;

pub const SESSIONS_SCHEMA_VERSION: u32 = 1;
pub const SHADOW_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    DirectManaged,
    SteamNative,
    Prism,
    GioCompat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    RunningTracked,
    RunningUntracked,
    TrackingLost,
    Stopping,
    StopUnconfirmed,
    Ended,
    Failed,
    Unknown,
}

impl SessionState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::RunningTracked
                | Self::RunningUntracked
                | Self::TrackingLost
                | Self::Stopping
                | Self::StopUnconfirmed
                | Self::Unknown
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Ended | Self::Failed)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::RunningTracked => "running_tracked",
            Self::RunningUntracked => "running_untracked",
            Self::TrackingLost => "tracking_lost",
            Self::Stopping => "stopping",
            Self::StopUnconfirmed => "stop_unconfirmed",
            Self::Ended => "ended",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Confirmed,
    Probable,
    Heuristic,
    Lost,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub can_detect_start: bool,
    pub can_detect_end: bool,
    pub can_focus: bool,
    pub can_stop: bool,
    pub can_emergency_stop: bool,
    pub confidence: Confidence,
}

impl SessionCapabilities {
    pub fn direct_managed() -> Self {
        Self {
            can_detect_start: true,
            can_detect_end: true,
            can_focus: true,
            can_stop: true,
            can_emergency_stop: false,
            confidence: Confidence::Confirmed,
        }
    }

    fn tracking_lost(self) -> Self {
        Self {
            can_detect_start: self.can_detect_start,
            can_detect_end: false,
            can_focus: self.can_focus,
            can_stop: self.can_stop,
            can_emergency_stop: false,
            confidence: Confidence::Lost,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemdHandle {
    pub unit: String,
    #[serde(default)]
    pub invocation_id: Option<String>,
    #[serde(default)]
    pub control_group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SupervisorHandle {
    pub pid: u32,
    pub starttime_ticks: u64,
    pub events_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameSession {
    pub id: String,
    pub game_id: String,
    pub game_title: String,
    pub profile_id: String,
    pub backend: BackendKind,
    pub state: SessionState,
    pub started_at_unix: u64,
    #[serde(default)]
    pub ended_at_unix: Option<u64>,
    #[serde(default)]
    pub last_seen_unix: u64,
    pub boot_id: String,
    #[serde(default)]
    pub systemd: Option<SystemdHandle>,
    #[serde(default)]
    pub supervisor: Option<SupervisorHandle>,
    #[serde(default)]
    pub main_pid: Option<u32>,
    #[serde(default)]
    pub main_starttime_ticks: Option<u64>,
    #[serde(default)]
    pub cgroup: Option<String>,
    #[serde(default)]
    pub capabilities: Option<SessionCapabilities>,
    #[serde(default)]
    pub message: Option<String>,
}

impl GameSession {
    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    pub fn capabilities(&self) -> SessionCapabilities {
        self.capabilities
            .unwrap_or_else(SessionCapabilities::direct_managed)
    }

    pub fn label(&self) -> String {
        format!(
            "{} [{} {}]",
            self.game_title,
            self.backend_name(),
            self.state.label()
        )
    }

    fn backend_name(&self) -> &'static str {
        match self.backend {
            BackendKind::DirectManaged => "direct",
            BackendKind::SteamNative => "steam",
            BackendKind::Prism => "prism",
            BackendKind::GioCompat => "gio",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionsFile {
    #[serde(default = "sessions_schema")]
    schema_version: u32,
    #[serde(default)]
    sessions: Vec<GameSession>,
}

fn sessions_schema() -> u32 {
    SESSIONS_SCHEMA_VERSION
}

impl Default for SessionsFile {
    fn default() -> Self {
        Self {
            schema_version: SESSIONS_SCHEMA_VERSION,
            sessions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ShadowFile {
    #[serde(default = "shadow_schema")]
    schema_version: u32,
    #[serde(default)]
    date: String,
    #[serde(default)]
    profiles: BTreeMap<String, u64>,
}

fn shadow_schema() -> u32 {
    SHADOW_SCHEMA_VERSION
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Started { title: String },
    Ended { title: String, state: SessionState },
    TrackingLost { title: String },
    StartFailed { title: String, message: String },
    StopRequested { title: String },
    FocusResult { title: String, message: String },
    Recovery { ended: usize, tracking_lost: usize },
}

#[derive(Debug)]
struct StartRequest {
    session: GameSession,
    launch: DirectManagedLaunch,
}

#[derive(Debug)]
enum ManagerCommand {
    Start(Box<StartRequest>),
    Stop { id: String },
    Shutdown,
}

pub struct SessionManagerHandle {
    paths: XdgPaths,
    commands: Sender<ManagerCommand>,
    events: Receiver<SessionEvent>,
    events_tx: Sender<SessionEvent>,
    shared: Arc<Mutex<Vec<GameSession>>>,
    shadow: Arc<Mutex<BTreeMap<String, u64>>>,
    join: Option<JoinHandle<()>>,
}

impl SessionManagerHandle {
    /// Load persisted sessions, reconcile them against the current boot/unit
    /// state, and start the background manager thread.
    pub fn new(paths: XdgPaths) -> (Self, Option<String>) {
        let supervisor_program = supervisor_program();
        let (mut file, warning) = load_sessions(&paths);
        let boot = boot_id();
        let recovered = reconcile_sessions(&mut file.sessions, &boot);
        let _ = save_sessions(&paths, &file.sessions);
        let shadow = load_shadow(&paths).unwrap_or_default();
        let shared = Arc::new(Mutex::new(file.sessions));
        let shadow_map = Arc::new(Mutex::new(shadow.profiles.clone()));
        let (commands_tx, commands_rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let shared_for_thread = Arc::clone(&shared);
        let shadow_for_thread = Arc::clone(&shadow_map);
        let events_for_thread = events_tx.clone();
        let paths_for_thread = paths.clone();
        let join = thread::spawn(move || {
            manager_loop(
                paths_for_thread,
                supervisor_program,
                commands_rx,
                events_for_thread,
                shared_for_thread,
                shadow_for_thread,
            );
        });
        if recovered > 0 {
            log_info(
                "session",
                format!("{recovered} gespeicherte Sitzung(en) beim Start abgeglichen."),
            );
        }
        (
            Self {
                paths,
                commands: commands_tx,
                events: events_rx,
                events_tx,
                shared,
                shadow: shadow_map,
                join: Some(join),
            },
            warning,
        )
    }

    pub fn snapshot(&self) -> Vec<GameSession> {
        self.shared
            .lock()
            .map(|sessions| sessions.clone())
            .unwrap_or_default()
    }

    pub fn active_session(&self) -> Option<GameSession> {
        self.snapshot()
            .into_iter()
            .rev()
            .find(GameSession::is_active)
    }

    pub fn drain_events(&self) -> Vec<SessionEvent> {
        self.events.try_iter().collect()
    }

    pub fn shadow_seconds_for(&self, profile_id: &str) -> u64 {
        self.shadow
            .lock()
            .ok()
            .and_then(|map| map.get(profile_id).copied())
            .unwrap_or(0)
    }

    pub fn start_direct_managed(
        &self,
        game: &GameEntry,
        profile_id: &str,
    ) -> Result<String, String> {
        if game.launch_method != LaunchMethod::DirectManaged {
            return Err("Dieser Eintrag ist keine verwaltete Direktsitzung.".to_owned());
        }
        let Some(launch) = game.managed_launch.clone() else {
            return Err("Dem Eintrag fehlt die verwaltete Startkonfiguration.".to_owned());
        };
        if !launch.program.is_absolute() || !launch.program.is_file() {
            return Err(format!(
                "Das verwaltete Programm wurde nicht gefunden: {}",
                launch.program.display()
            ));
        }
        if let Some(active) = self.active_session() {
            if active.game_id == game.id && active.profile_id == profile_id {
                return Err("Diese Sitzung läuft bereits.".to_owned());
            }
        }
        let existing: Vec<String> = self
            .snapshot()
            .into_iter()
            .map(|session| session.id)
            .collect();
        let session_id = new_id("session", &existing);
        let boot = boot_id();
        let now = now_unix();
        let unit = unit_name(&session_id);
        let events_path = self
            .paths
            .session_events_dir()
            .join(format!("{session_id}.jsonl"));
        if let Some(parent) = events_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("Sitzungsverzeichnis {}: {err}", parent.display()))?;
        }
        let session = GameSession {
            id: session_id.clone(),
            game_id: game.id.clone(),
            game_title: game.title(),
            profile_id: profile_id.to_owned(),
            backend: BackendKind::DirectManaged,
            state: SessionState::Starting,
            started_at_unix: now,
            ended_at_unix: None,
            last_seen_unix: now,
            boot_id: boot.clone(),
            systemd: Some(SystemdHandle {
                unit: unit.clone(),
                invocation_id: None,
                control_group: None,
            }),
            supervisor: Some(SupervisorHandle {
                pid: 0,
                starttime_ticks: 0,
                events_path: events_path.clone(),
            }),
            main_pid: None,
            main_starttime_ticks: None,
            cgroup: None,
            capabilities: Some(SessionCapabilities::direct_managed()),
            message: Some("Sitzung wird gestartet".to_owned()),
        };
        self.commands
            .send(ManagerCommand::Start(Box::new(StartRequest {
                session,
                launch,
            })))
            .map_err(|_| "Session-Manager ist nicht erreichbar.".to_owned())?;
        Ok(session_id)
    }

    pub fn stop_session(&self, session_id: &str) -> Result<(), String> {
        self.commands
            .send(ManagerCommand::Stop {
                id: session_id.to_owned(),
            })
            .map_err(|_| "Session-Manager ist nicht erreichbar.".to_owned())
    }

    /// Best-effort KWin activation of the game's known window PID.
    pub fn focus_session(&self, session_id: &str) -> Result<(), String> {
        let Some(session) = self
            .snapshot()
            .into_iter()
            .find(|session| session.id == session_id)
        else {
            return Err("Sitzung nicht gefunden.".to_owned());
        };
        let Some(pid) = session.main_pid else {
            return Err("Für diese Sitzung ist noch keine Fenster-PID bekannt.".to_owned());
        };
        let title = session.game_title.clone();
        let events = self.events_tx.clone();
        thread::spawn(move || {
            let result = crate::kwin_activation::activate_pid(pid);
            let message = match result {
                Ok(()) => "Fokus wurde best-effort angefordert.".to_owned(),
                Err(err) => err,
            };
            let _ = events.send(SessionEvent::FocusResult { title, message });
        });
        Ok(())
    }

    pub fn shutdown(&mut self) {
        let _ = self.commands.send(ManagerCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for SessionManagerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn supervisor_program() -> PathBuf {
    if let Some(explicit) = std::env::var_os("CAPYDECK_SUPERVISOR") {
        return PathBuf::from(explicit);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("capydeck-session-supervisor");
            if sibling.is_file() {
                return sibling;
            }
        }
        // Development fallback: same target directory as the main binary.
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("capydeck-session-supervisor");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("capydeck-session-supervisor")
}

fn unit_name(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    format!("capydeck-{safe}.service")
}

fn manager_loop(
    paths: XdgPaths,
    supervisor_program: PathBuf,
    commands: Receiver<ManagerCommand>,
    events: Sender<SessionEvent>,
    shared: Arc<Mutex<Vec<GameSession>>>,
    shadow: Arc<Mutex<BTreeMap<String, u64>>>,
) {
    let mut sessions: Vec<GameSession> = shared
        .lock()
        .map(|sessions| sessions.clone())
        .unwrap_or_default();
    let mut event_lines: HashMap<String, usize> = HashMap::new();
    let mut shadow_file = load_shadow(&paths).unwrap_or_default();
    let mut dirty = false;
    let mut last_save = Instant::now();
    let mut last_shadow_save = Instant::now();
    let mut last_shadow_log = Instant::now();

    loop {
        match commands.recv_timeout(Duration::from_millis(250)) {
            Ok(ManagerCommand::Shutdown) => {
                let _ = save_sessions(&paths, &sessions);
                update_shadow(&mut shadow_file, &sessions, &shadow);
                let _ = save_shadow(&paths, &shadow_file);
                break;
            }
            Ok(ManagerCommand::Start(request)) => {
                let request = *request;
                if let Err(err) = start_unit(&supervisor_program, &request) {
                    let mut session = request.session;
                    session.state = SessionState::Failed;
                    session.ended_at_unix = Some(now_unix());
                    session.message = Some(err.clone());
                    log_error("session", format!("{}: {}", session.game_title, err));
                    let _ = events.send(SessionEvent::StartFailed {
                        title: session.game_title.clone(),
                        message: err,
                    });
                    sessions.push(session);
                } else {
                    log_info(
                        "session",
                        format!(
                            "Sitzung {} für {} gestartet.",
                            request.session.id, request.session.game_title
                        ),
                    );
                    sessions.push(request.session);
                }
                dirty = true;
            }
            Ok(ManagerCommand::Stop { id }) => {
                if let Some(session) = sessions.iter_mut().find(|s| s.id == id) {
                    if session.is_active() {
                        if let Some(unit) = &session.systemd {
                            if let Err(err) = stop_unit(&unit.unit) {
                                session.message = Some(err.clone());
                                log_warn("session", &err);
                            } else {
                                session.state = SessionState::Stopping;
                                session.message = Some("Stopp angefordert".to_owned());
                                let _ = events.send(SessionEvent::StopRequested {
                                    title: session.game_title.clone(),
                                });
                            }
                        } else {
                            session.message = Some("Keine systemd-Unit vorhanden.".to_owned());
                        }
                        dirty = true;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = save_sessions(&paths, &sessions);
                break;
            }
        }

        let now = now_unix();
        for session in sessions.iter_mut().filter(|s| !s.state.is_terminal()) {
            poll_session(session, &mut event_lines, &events);
            if session.state.is_active()
                && !matches!(
                    session.state,
                    SessionState::Stopping | SessionState::StopUnconfirmed
                )
            {
                session.last_seen_unix = now;
            }
        }

        // Shadow time is the union of all session intervals for the local day.
        update_shadow(&mut shadow_file, &sessions, &shadow);
        if last_shadow_log.elapsed() >= Duration::from_secs(30) {
            last_shadow_log = Instant::now();
            log_info(
                "shadow-time",
                format!(
                    "Shadow-Sitzungszeit: {}",
                    shadow_file
                        .profiles
                        .iter()
                        .map(|(profile, seconds)| format!("{profile}={seconds}s"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }

        if let Ok(mut snapshot) = shared.lock() {
            *snapshot = sessions.clone();
        }
        if dirty || last_save.elapsed() >= Duration::from_secs(15) {
            let _ = save_sessions(&paths, &sessions);
            dirty = false;
            last_save = Instant::now();
        }
        if last_shadow_save.elapsed() >= Duration::from_secs(30) {
            let _ = save_shadow(&paths, &shadow_file);
            last_shadow_save = Instant::now();
        }

        // Keep the UI responsive while a session is in flight.
        if sessions.iter().any(GameSession::is_active) {
            // The UI requests repaints itself; this just avoids a busy loop.
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn start_unit(supervisor_program: &Path, request: &StartRequest) -> Result<(), String> {
    let session = &request.session;
    let Some(systemd) = &session.systemd else {
        return Err("Sitzung hat keine systemd-Unit.".to_owned());
    };
    let launch = &request.launch;
    let cwd = launch
        .working_dir
        .clone()
        .or_else(|| launch.program.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("/"));
    let events_path = session
        .supervisor
        .as_ref()
        .map(|s| s.events_path.clone())
        .ok_or_else(|| "Sitzung hat keinen Ereignispfad.".to_owned())?;
    // Keep the supervisor's event file fresh for this session.
    let _ = fs::write(&events_path, b"");

    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--unit"])
        .arg(&systemd.unit)
        .args([
            "--collect",
            "--property=Type=exec",
            "--property=ExitType=cgroup",
            "--property=KillMode=control-group",
            "--working-directory",
        ])
        .arg(&cwd)
        .arg("--")
        .arg(supervisor_program)
        .arg("--wait")
        .arg("cgroup")
        .arg("--settle-ms")
        .arg("300")
        .arg("--events")
        .arg(&events_path)
        .arg("--")
        .arg(&launch.program)
        .args(&launch.args);
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("systemd-run konnte nicht gestartet werden: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if detail.is_empty() {
            format!(
                "systemd-run ist mit Status {} fehlgeschlagen.",
                output.status
            )
        } else {
            format!(
                "systemd-run ist mit Status {} fehlgeschlagen: {detail}",
                output.status
            )
        })
    }
}

fn stop_unit(unit: &str) -> Result<(), String> {
    let output = Command::new("systemctl")
        .args(["--user", "stop", "--no-block", unit])
        .output()
        .map_err(|err| format!("systemctl stop konnte nicht gestartet werden: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl stop ist mit Status {} fehlgeschlagen: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn poll_session(
    session: &mut GameSession,
    event_lines: &mut HashMap<String, usize>,
    events: &Sender<SessionEvent>,
) {
    let previous = session.state;
    let mut events_seen = Vec::new();
    if let Some(supervisor) = &session.supervisor {
        events_seen = read_events(&supervisor.events_path, event_lines);
    }
    let status = session
        .systemd
        .as_ref()
        .and_then(|unit| systemd_status(&unit.unit));

    let mut main_exit = false;
    let mut supervisor_exit = false;
    for event in &events_seen {
        let name = event.get("event").and_then(|v| v.as_str()).unwrap_or("");
        match name {
            "supervisor_start" => {
                if let Some(pid) = event
                    .get("pid")
                    .and_then(|v| v.as_str())
                    .and_then(|v| v.parse::<u32>().ok())
                {
                    let start = event
                        .get("starttime")
                        .and_then(|v| v.as_str())
                        .and_then(|v| v.parse::<u64>().ok())
                        .or_else(|| read_starttime(pid))
                        .unwrap_or(0);
                    if let Some(sup) = &mut session.supervisor {
                        sup.pid = pid;
                        sup.starttime_ticks = start;
                    }
                }
            }
            "spawn" => {
                if let Some(pid) = event
                    .get("pid")
                    .and_then(|v| v.as_str())
                    .and_then(|v| v.parse::<u32>().ok())
                {
                    session.main_pid = Some(pid);
                    session.main_starttime_ticks = event
                        .get("starttime")
                        .and_then(|v| v.as_str())
                        .and_then(|v| v.parse::<u64>().ok());
                    session.cgroup = event
                        .get("cgroup")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                }
                if session.state == SessionState::Starting {
                    session.state = SessionState::RunningTracked;
                    session.message = Some("Sitzung läuft".to_owned());
                }
            }
            "main_exit" | "exit" => {
                let pid = event
                    .get("pid")
                    .and_then(|v| v.as_str())
                    .and_then(|v| v.parse::<u32>().ok());
                if name == "main_exit" || pid == session.main_pid {
                    main_exit = true;
                }
            }
            "supervisor_exit" => {
                supervisor_exit = true;
                if event.get("reason").and_then(|v| v.as_str()) == Some("cgroup_empty") {
                    session.state = SessionState::Ended;
                    session.ended_at_unix = Some(now_unix());
                    session.message = Some("Sitzung beendet".to_owned());
                }
            }
            "spawn_failed" => {
                session.state = SessionState::Failed;
                session.ended_at_unix = Some(now_unix());
                session.message = event
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| Some("Start fehlgeschlagen".to_owned()));
            }
            "cgroup_changed" => {
                if let Some(to) = event.get("to").and_then(|v| v.as_str()) {
                    session.cgroup = Some(to.to_owned());
                }
            }
            _ => {}
        }
    }

    if let Some(status) = status {
        if let Some(systemd) = &mut session.systemd {
            systemd.invocation_id = status.invocation_id.clone();
            systemd.control_group = status.control_group.clone();
        }
        if !status.active {
            if !session.state.is_terminal() {
                session.state = SessionState::Ended;
                session.ended_at_unix = Some(now_unix());
                session.message = Some("systemd-Unit beendet".to_owned());
            }
        } else {
            let supervisor_alive = session
                .supervisor
                .as_ref()
                .map(|sup| process_matches(sup.pid, sup.starttime_ticks))
                .unwrap_or(false);
            if supervisor_alive {
                if main_exit {
                    if !session.state.is_terminal() {
                        session.state = SessionState::Stopping;
                        session.message = Some("Hauptprozess beendet, warte auf Gruppe".to_owned());
                    }
                } else if !session.state.is_terminal() {
                    session.state = SessionState::RunningTracked;
                    session.message = Some("Sitzung läuft".to_owned());
                }
            } else if supervisor_exit || !session.state.is_terminal() {
                session.state = SessionState::TrackingLost;
                session.message =
                    Some("Supervisor nicht mehr aktiv; systemd-Unit läuft weiter.".to_owned());
                session.capabilities = Some(session.capabilities().tracking_lost());
            }
        }
    } else if session.state == SessionState::Starting
        && now_unix().saturating_sub(session.started_at_unix) > 30
    {
        session.state = SessionState::Failed;
        session.ended_at_unix = Some(now_unix());
        session.message = Some("systemd-Unit wurde nicht gefunden.".to_owned());
    }

    if session.state == SessionState::Stopping
        && now_unix().saturating_sub(session.last_seen_unix) > 30
    {
        session.state = SessionState::StopUnconfirmed;
        session.message = Some("Stopp angefordert, Prozess reagiert nicht.".to_owned());
    }

    if previous.is_active() && session.state.is_terminal() {
        let _ = events.send(SessionEvent::Ended {
            title: session.game_title.clone(),
            state: session.state,
        });
    } else if previous != SessionState::TrackingLost && session.state == SessionState::TrackingLost
    {
        let _ = events.send(SessionEvent::TrackingLost {
            title: session.game_title.clone(),
        });
    } else if previous == SessionState::Starting && session.state == SessionState::RunningTracked {
        let _ = events.send(SessionEvent::Started {
            title: session.game_title.clone(),
        });
    }
}

#[derive(Debug, Default)]
struct SystemdStatus {
    active: bool,
    invocation_id: Option<String>,
    control_group: Option<String>,
}

fn systemd_status(unit: &str) -> Option<SystemdStatus> {
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            unit,
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            "-p",
            "ControlGroup",
            "-p",
            "InvocationID",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut active = false;
    let mut invocation_id = None;
    let mut control_group = None;
    let mut loaded = true;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("LoadState=") {
            loaded = value != "not-found";
        } else if let Some(value) = line.strip_prefix("ActiveState=") {
            active = value == "active";
        } else if let Some(value) = line.strip_prefix("ControlGroup=") {
            if !value.is_empty() {
                control_group = Some(value.to_owned());
            }
        } else if let Some(value) = line.strip_prefix("InvocationID=") {
            if !value.is_empty() {
                invocation_id = Some(value.to_owned());
            }
        }
    }
    if !loaded {
        return Some(SystemdStatus {
            active: false,
            invocation_id: None,
            control_group: None,
        });
    }
    Some(SystemdStatus {
        active,
        invocation_id,
        control_group,
    })
}

fn read_events(path: &Path, lines_seen: &mut HashMap<String, usize>) -> Vec<serde_json::Value> {
    let key = path.display().to_string();
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let seen = lines_seen.get(&key).copied().unwrap_or(0);
    let start = if lines.len() < seen { 0 } else { seen };
    let mut events = Vec::new();
    for line in lines.iter().skip(start) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            events.push(value);
        }
    }
    lines_seen.insert(key, lines.len());
    events
}

fn process_matches(pid: u32, starttime: u64) -> bool {
    if pid == 0 || starttime == 0 {
        return false;
    }
    read_starttime(pid).is_some_and(|value| value == starttime)
}

fn read_starttime(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.rfind(')')?;
    let rest = stat.get(end + 2..)?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn today_string() -> String {
    Local::now().date_naive().format("%Y-%m-%d").to_string()
}

fn day_start_unix() -> u64 {
    let now = Local::now();
    let naive = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap_or_else(|| now.naive_local());
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|value| value.timestamp().max(0) as u64)
        .unwrap_or(0)
}

fn update_shadow(
    shadow: &mut ShadowFile,
    sessions: &[GameSession],
    shared: &Arc<Mutex<BTreeMap<String, u64>>>,
) {
    let day_start = day_start_unix();
    let now = now_unix();
    update_shadow_at(shadow, sessions, shared, day_start, now);
}

fn update_shadow_at(
    shadow: &mut ShadowFile,
    sessions: &[GameSession],
    shared: &Arc<Mutex<BTreeMap<String, u64>>>,
    day_start: u64,
    now: u64,
) {
    if shadow.date != today_string() {
        shadow.date = today_string();
        shadow.profiles.clear();
    }
    let mut intervals: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    for session in sessions {
        let start = session.started_at_unix.max(day_start);
        let end = session.ended_at_unix.unwrap_or(now).max(start);
        if end <= day_start || start > now {
            continue;
        }
        intervals
            .entry(session.profile_id.clone())
            .or_default()
            .push((start, end));
    }
    let mut result = BTreeMap::new();
    for (profile, mut spans) in intervals {
        spans.sort_unstable();
        let mut total = 0u64;
        let mut current: Option<(u64, u64)> = None;
        for (start, end) in spans {
            match current {
                None => current = Some((start, end)),
                Some((cur_start, cur_end)) if start <= cur_end => {
                    current = Some((cur_start, cur_end.max(end)));
                }
                Some((cur_start, cur_end)) => {
                    total = total.saturating_add(cur_end.saturating_sub(cur_start));
                    current = Some((start, end));
                }
            }
        }
        if let Some((start, end)) = current {
            total = total.saturating_add(end.saturating_sub(start));
        }
        result.insert(profile, total);
    }
    shadow.schema_version = SHADOW_SCHEMA_VERSION;
    shadow.profiles = result.clone();
    if let Ok(mut shared) = shared.lock() {
        *shared = result;
    }
}

fn load_sessions(paths: &XdgPaths) -> (SessionsFile, Option<String>) {
    let path = paths.sessions_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (SessionsFile::default(), None)
        }
        Err(err) => {
            return (
                SessionsFile::default(),
                Some(format!("sessions.json konnte nicht gelesen werden: {err}")),
            )
        }
    };
    let mut file: SessionsFile = match serde_json::from_slice(&bytes) {
        Ok(file) => file,
        Err(err) => {
            let backup = crate::storage::backup_file(&path).ok();
            let message = format!(
                "sessions.json ist ungültig ({err}). {}",
                backup
                    .as_ref()
                    .map(|path| format!("Backup: {}", path.display()))
                    .unwrap_or_else(|| "Kein Backup möglich.".to_owned())
            );
            return (SessionsFile::default(), Some(message));
        }
    };
    if file.schema_version > SESSIONS_SCHEMA_VERSION {
        let _ = crate::storage::backup_file(&path);
        return (
            SessionsFile::default(),
            Some(format!(
                "sessions.json verwendet Schema {}, CapyDeck unterstützt höchstens {}.",
                file.schema_version, SESSIONS_SCHEMA_VERSION
            )),
        );
    }
    file.schema_version = SESSIONS_SCHEMA_VERSION;
    (file, None)
}

fn save_sessions(paths: &XdgPaths, sessions: &[GameSession]) -> Result<(), String> {
    let file = SessionsFile {
        schema_version: SESSIONS_SCHEMA_VERSION,
        sessions: prune_sessions(sessions.to_vec()),
    };
    let json = serde_json::to_vec_pretty(&file)
        .map_err(|err| format!("Sitzungen konnten nicht serialisiert werden: {err}"))?;
    crate::storage::atomic_write(&paths.sessions_path(), &json, false)
        .map_err(|err| format!("sessions.json konnte nicht gespeichert werden: {err}"))
}

fn load_shadow(paths: &XdgPaths) -> Result<ShadowFile, String> {
    let path = paths.shadow_timekeeping_path();
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| format!("shadow-timekeeping.json ist ungültig: {err}")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ShadowFile {
            schema_version: SHADOW_SCHEMA_VERSION,
            date: today_string(),
            profiles: BTreeMap::new(),
        }),
        Err(err) => Err(format!(
            "shadow-timekeeping.json konnte nicht gelesen werden: {err}"
        )),
    }
}

fn save_shadow(paths: &XdgPaths, shadow: &ShadowFile) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(shadow)
        .map_err(|err| format!("Shadow-Zeit konnte nicht serialisiert werden: {err}"))?;
    crate::storage::atomic_write(&paths.shadow_timekeeping_path(), &json, false)
        .map_err(|err| format!("shadow-timekeeping.json konnte nicht gespeichert werden: {err}"))
}

fn reconcile_sessions(sessions: &mut Vec<GameSession>, current_boot: &str) -> usize {
    let now = now_unix();
    let mut changed = 0;
    for session in sessions.iter_mut() {
        if session.state.is_terminal() {
            continue;
        }
        if session.boot_id != current_boot {
            session.state = SessionState::Ended;
            session.ended_at_unix = Some(now);
            session.message = Some("Systemneustart erkannt".to_owned());
            changed += 1;
            continue;
        }
        let status = session
            .systemd
            .as_ref()
            .and_then(|unit| systemd_status(&unit.unit));
        match status {
            Some(status) if status.active => {
                if let Some(systemd) = &mut session.systemd {
                    systemd.invocation_id = status.invocation_id;
                    systemd.control_group = status.control_group;
                }
                let supervisor_alive = session
                    .supervisor
                    .as_ref()
                    .map(|sup| process_matches(sup.pid, sup.starttime_ticks))
                    .unwrap_or(false);
                if supervisor_alive {
                    session.state = SessionState::RunningTracked;
                    session.message = Some("Sitzung nach Neustart wiedererkannt".to_owned());
                } else {
                    session.state = SessionState::TrackingLost;
                    session.capabilities = Some(session.capabilities().tracking_lost());
                    session.message = Some("Unit läuft, Supervisor fehlt; TrackingLost".to_owned());
                }
                changed += 1;
            }
            _ => {
                session.state = SessionState::Ended;
                session.ended_at_unix = Some(now);
                session.message = Some("Unit beim Start nicht aktiv".to_owned());
                changed += 1;
            }
        }
    }
    sessions.retain(|session| {
        session.is_active()
            || session
                .ended_at_unix
                .map(|ended| now.saturating_sub(ended) < 86_400)
                .unwrap_or(true)
    });
    if sessions.len() > 50 {
        sessions.sort_by_key(|session| session.started_at_unix);
        let remove = sessions.len() - 50;
        sessions.drain(0..remove);
    }
    changed
}

fn prune_sessions(mut sessions: Vec<GameSession>) -> Vec<GameSession> {
    let now = now_unix();
    sessions.retain(|session| {
        session.is_active()
            || session
                .ended_at_unix
                .map(|ended| now.saturating_sub(ended) < 86_400)
                .unwrap_or(true)
    });
    if sessions.len() > 50 {
        sessions.sort_by_key(|session| session.started_at_unix);
        let remove = sessions.len() - 50;
        sessions.drain(0..remove);
    }
    sessions
}

/// Prepare a managed Ryujinx root that shares saves, firmware and profiles
/// with the user's installation while keeping a CapyDeck-specific Config.json.
pub fn prepare_managed_ryujinx_root(user_root: &Path, managed_root: &Path) -> Result<(), String> {
    let user_config = user_root.join("Config.json");
    if !user_config.is_file() {
        return Err(format!(
            "Ryujinx-Konfiguration nicht gefunden: {}",
            user_config.display()
        ));
    }
    fs::create_dir_all(managed_root)
        .map_err(|err| format!("Managed Ryujinx-Root {}: {err}", managed_root.display()))?;
    let mut config: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&user_config)
            .map_err(|err| format!("Ryujinx-Config {}: {err}", user_config.display()))?,
    )
    .map_err(|err| format!("Ryujinx-Config ist ungültiges JSON: {err}"))?;
    if let Some(object) = config.as_object_mut() {
        object.insert("start_fullscreen".into(), serde_json::Value::Bool(true));
        object.insert(
            "remember_window_state".into(),
            serde_json::Value::Bool(false),
        );
        object.insert("show_confirm_exit".into(), serde_json::Value::Bool(false));
    }
    let config_text = serde_json::to_vec_pretty(&config)
        .map_err(|err| format!("Ryujinx-Config konnte nicht serialisiert werden: {err}"))?;
    fs::write(managed_root.join("Config.json"), config_text).map_err(|err| {
        format!(
            "Managed Ryujinx-Config {}: {err}",
            managed_root.join("Config.json").display()
        )
    })?;
    for directory in ["bis", "system", "games", "profiles", "mods", "sdcard"] {
        let source = user_root.join(directory);
        let target = managed_root.join(directory);
        if source.exists() && !target.exists() {
            std::os::unix::fs::symlink(&source, &target).map_err(|err| {
                format!(
                    "Managed Ryujinx-Symlink {} -> {}: {err}",
                    target.display(),
                    source.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, profile: &str, start: u64, end: Option<u64>) -> GameSession {
        GameSession {
            id: id.into(),
            game_id: "g".into(),
            game_title: "Game".into(),
            profile_id: profile.into(),
            backend: BackendKind::DirectManaged,
            state: if end.is_some() {
                SessionState::Ended
            } else {
                SessionState::RunningTracked
            },
            started_at_unix: start,
            ended_at_unix: end,
            last_seen_unix: start,
            boot_id: "boot".into(),
            systemd: None,
            supervisor: None,
            main_pid: None,
            main_starttime_ticks: None,
            cgroup: None,
            capabilities: Some(SessionCapabilities::direct_managed()),
            message: None,
        }
    }

    #[test]
    fn shadow_union_does_not_double_count_parallel_sessions() {
        let today = today_string();
        let day_start = day_start_unix();
        let now = day_start + 1000;
        let mut shadow = ShadowFile {
            schema_version: SHADOW_SCHEMA_VERSION,
            date: today,
            profiles: BTreeMap::new(),
        };
        let shared = Arc::new(Mutex::new(BTreeMap::new()));
        let sessions = vec![
            session("a", "kid", day_start + 100, Some(day_start + 400)),
            session("b", "kid", day_start + 200, Some(day_start + 500)),
        ];
        update_shadow_at(&mut shadow, &sessions, &shared, day_start, now);
        assert_eq!(shadow.profiles.get("kid").copied(), Some(400));
    }

    #[test]
    fn managed_ryujinx_root_shares_state_and_overrides_config() {
        let tmp = tempfile::tempdir().unwrap();
        let user_root = tmp.path().join("Ryujinx");
        let managed = tmp.path().join("managed");
        fs::create_dir_all(user_root.join("bis")).unwrap();
        fs::create_dir_all(user_root.join("profiles")).unwrap();
        fs::write(
            user_root.join("Config.json"),
            r#"{"start_fullscreen":false,"remember_window_state":true,"show_confirm_exit":true,"res_scale":1}"#,
        )
        .unwrap();
        prepare_managed_ryujinx_root(&user_root, &managed).unwrap();
        let config: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(managed.join("Config.json")).unwrap())
                .unwrap();
        assert_eq!(config["start_fullscreen"], true);
        assert_eq!(config["remember_window_state"], false);
        assert_eq!(config["show_confirm_exit"], false);
        assert_eq!(config["res_scale"], 1);
        assert!(fs::symlink_metadata(managed.join("bis"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(managed.join("profiles"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn session_state_terminality() {
        assert!(SessionState::Ended.is_terminal());
        assert!(SessionState::Failed.is_terminal());
        assert!(!SessionState::TrackingLost.is_terminal());
        assert!(SessionState::TrackingLost.is_active());
    }
}

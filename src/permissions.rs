//! Controller/device permissions.
//!
//! The controller-home chord needs read access to gamepad event devices. A
//! user's membership in the `input` group is only one possible source of that
//! access (the other common one is an active-session `uaccess` ACL), so the UI
//! must check the devices themselves instead of treating the group as proof.
//!
//! On Fedora Atomic/Bazzite the system group database may live in
//! `/usr/lib/group` and `usermod` alone is not the supported path. Bazzite's
//! official `ujust add-user-to-input-group` recipe is preferred there.

use std::env;
use std::fs::{self, File};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputGroupStatus {
    Active,
    ConfiguredNeedsRelogin,
    Missing,
    GroupMissing,
    Unknown,
}

impl InputGroupStatus {
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Active => "permission-input-active",
            Self::ConfiguredNeedsRelogin => "permission-input-configured",
            Self::Missing => "permission-input-missing",
            Self::GroupMissing => "permission-input-group-missing",
            Self::Unknown => "permission-input-unknown",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

/// Actual readable gamepad access, independent of group membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAccessStatus {
    Ok,
    NoGamepad,
    PermissionDenied,
    Unknown,
}

impl InputAccessStatus {
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Ok => "permission-device-ok",
            Self::NoGamepad => "permission-device-no-gamepad",
            Self::PermissionDenied => "permission-device-denied",
            Self::Unknown => "permission-device-unknown",
        }
    }

    pub fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }

    pub fn needs_setup(self) -> bool {
        matches!(self, Self::PermissionDenied | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamepadDevice {
    pub event_path: PathBuf,
    pub name: String,
    pub phys: String,
    pub virtual_device: bool,
    pub readable: bool,
    pub error: Option<String>,
}

pub fn current_username() -> Result<String, String> {
    let output = Command::new("id")
        .arg("-un")
        .output()
        .map_err(|err| format!("Benutzername konnte nicht ermittelt werden: {err}"))?;
    if !output.status.success() {
        return Err("Benutzername konnte nicht ermittelt werden.".to_owned());
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if name.is_empty() {
        return Err("Benutzername ist leer.".to_owned());
    }
    Ok(name)
}

fn groups_for(user: Option<&str>) -> Result<Vec<String>, String> {
    let mut command = Command::new("id");
    command.arg("-nG");
    if let Some(user) = user {
        command.arg(user);
    }
    let output = command
        .output()
        .map_err(|err| format!("Gruppen konnten nicht gelesen werden: {err}"))?;
    if !output.status.success() {
        return Err("Gruppen konnten nicht gelesen werden.".to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

pub fn effective_groups() -> Option<Vec<String>> {
    groups_for(None).ok()
}

pub fn configured_groups() -> Option<Vec<String>> {
    let user = current_username().ok()?;
    groups_for(Some(&user)).ok()
}

pub(crate) fn group_line_exists_in(path: &Path, group: &str) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    text.lines().any(|line| {
        line.split(':')
            .next()
            .is_some_and(|name| name.trim() == group)
    })
}

/// Check the full group database visible to NSS and the Atomic fallback files.
pub fn input_group_defined() -> bool {
    if Command::new("getent")
        .args(["group", "input"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return true;
    }
    ["/etc/group", "/usr/lib/group", "/lib/group"]
        .iter()
        .any(|path| group_line_exists_in(Path::new(path), "input"))
}

pub fn input_group_status() -> InputGroupStatus {
    let Some(current) = effective_groups() else {
        return InputGroupStatus::Unknown;
    };
    if current.iter().any(|group| group == "input") {
        return InputGroupStatus::Active;
    }
    if configured_groups()
        .unwrap_or_default()
        .iter()
        .any(|group| group == "input")
    {
        return InputGroupStatus::ConfiguredNeedsRelogin;
    }
    if !input_group_defined() {
        return InputGroupStatus::GroupMissing;
    }
    InputGroupStatus::Missing
}

fn proc_field<'a>(block: &'a str, prefix: &str) -> Option<&'a str> {
    block
        .lines()
        .find_map(|line| line.strip_prefix(prefix).map(str::trim))
}

fn unquote(value: &str) -> String {
    value.trim().trim_matches('"').trim().to_owned()
}

fn gamepad_candidate(name: &str, handlers: &str) -> bool {
    if handlers
        .split_whitespace()
        .any(|handler| handler.starts_with("js"))
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    [
        "gamepad",
        "game pad",
        "joystick",
        "controller",
        "dualshock",
        "dualsense",
        "x-box",
        "xbox",
        "8bitdo",
        "pro controller",
        "steam virtual",
        "inputplumber",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(crate) fn parse_input_devices(text: &str) -> Vec<GamepadDevice> {
    let mut devices = Vec::new();
    for block in text.split("\n\n") {
        let Some(name) = proc_field(block, "N: Name=").map(unquote) else {
            continue;
        };
        let Some(handlers) = proc_field(block, "H: Handlers=") else {
            continue;
        };
        if !gamepad_candidate(&name, handlers) {
            continue;
        }
        let Some(event) = handlers
            .split_whitespace()
            .find(|handler| handler.starts_with("event"))
        else {
            continue;
        };
        let sysfs = proc_field(block, "S: Sysfs=").unwrap_or_default();
        let phys = proc_field(block, "P: Phys=").unwrap_or_default().to_owned();
        devices.push(GamepadDevice {
            event_path: PathBuf::from("/dev/input").join(event),
            name,
            phys,
            virtual_device: sysfs.contains("/devices/virtual/"),
            readable: false,
            error: None,
        });
    }
    devices
}

/// Enumerate gamepad event devices and test actual read access. This never
/// reads events and never opens keyboard/mouse devices.
pub fn gamepad_devices() -> Vec<GamepadDevice> {
    let Ok(text) = fs::read_to_string("/proc/bus/input/devices") else {
        return Vec::new();
    };
    let mut devices = parse_input_devices(&text);
    for device in &mut devices {
        match File::open(&device.event_path) {
            Ok(_) => {
                device.readable = true;
                device.error = None;
            }
            Err(err) => {
                device.readable = false;
                device.error = Some(err.to_string());
            }
        }
    }
    devices
}

pub fn input_access_status_from(devices: &[GamepadDevice]) -> InputAccessStatus {
    if devices.is_empty() {
        return InputAccessStatus::NoGamepad;
    }
    if devices.iter().any(|device| device.readable) {
        InputAccessStatus::Ok
    } else {
        InputAccessStatus::PermissionDenied
    }
}

pub fn input_access_status() -> InputAccessStatus {
    input_access_status_from(&gamepad_devices())
}

pub fn os_release_field(key: &str) -> Option<String> {
    let text = fs::read_to_string("/etc/os-release").ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name == key).then(|| unquote(value))
    })
}

pub(crate) fn os_release_is_atomic(text: &str) -> bool {
    let field = |key: &str| {
        text.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name == key).then(|| unquote(value))
        })
    };
    let id = field("ID").unwrap_or_default().to_ascii_lowercase();
    let variant = field("VARIANT_ID").unwrap_or_default().to_ascii_lowercase();
    matches!(
        id.as_str(),
        "bazzite" | "silverblue" | "kinoite" | "bluefin" | "aurora"
    ) || variant.contains("atomic")
        || variant.contains("silverblue")
        || variant.contains("kinoite")
        || variant.contains("bazzite")
}

pub fn is_atomic_system() -> bool {
    Path::new("/run/ostree-booted").exists()
        || fs::read_to_string("/etc/os-release")
            .map(|text| os_release_is_atomic(&text))
            .unwrap_or(false)
}

pub fn is_bazzite() -> bool {
    let id = os_release_field("ID")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let variant = os_release_field("VARIANT_ID")
        .unwrap_or_default()
        .to_ascii_lowercase();
    id.contains("bazzite") || variant.contains("bazzite")
}

fn executable_in_path(name: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(name);
        candidate.is_file()
            && candidate
                .metadata()
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

pub fn ujust_available() -> bool {
    executable_in_path("ujust")
}

fn command_available(name: &str) -> bool {
    executable_in_path(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupOutcome {
    AlreadyActive,
    AddedNeedsRelogin,
}

fn run_privileged(command: &[String], label: &str) -> Result<(), String> {
    let mut runner = if command_available("pkexec") {
        let mut runner = Command::new("pkexec");
        runner.args(command);
        runner
    } else if std::io::stdin().is_terminal() && command_available("sudo") {
        let mut runner = Command::new("sudo");
        runner.args(command);
        runner
    } else {
        return Err(format!(
            "Keine grafische oder terminalbasierte Rechteausweitung verfügbar. Bitte manuell ausführen: {label}"
        ));
    };
    let output = runner
        .output()
        .map_err(|err| format!("Rechteausweitung konnte nicht gestartet werden: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{label} ist fehlgeschlagen: {}", stderr.trim()))
    }
}

fn run_ujust(user: &str) -> Result<(), String> {
    let home = env::var("HOME").unwrap_or_else(|_| "/home".to_owned());
    let mut command = vec![
        "env".to_owned(),
        format!("USER={user}"),
        format!("LOGNAME={user}"),
        format!("HOME={home}"),
        "ujust".to_owned(),
        "add-user-to-input-group".to_owned(),
        "add".to_owned(),
    ];
    if command_available("pkexec") {
        command.insert(0, "pkexec".to_owned());
        let mut runner = Command::new(&command[0]);
        runner.args(&command[1..]);
        let output = runner
            .output()
            .map_err(|err| format!("pkexec/ujust konnte nicht gestartet werden: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        return Err(format!(
            "ujust add-user-to-input-group ist fehlgeschlagen: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if std::io::stdin().is_terminal() && command_available("sudo") {
        // Keep the target user explicit: a plain `sudo ujust` would make
        // Bazzite's recipe operate on root.
        let mut runner = Command::new("sudo");
        runner.args(&command);
        let output = runner
            .output()
            .map_err(|err| format!("sudo/ujust konnte nicht gestartet werden: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        return Err(format!(
            "ujust add-user-to-input-group ist fehlgeschlagen: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Err(
        "Bitte Bazzite Portal → Tweak System → Add input to user groups verwenden oder im Terminal `ujust add-user-to-input-group add` ausführen."
            .to_owned(),
    )
}

pub fn setup_input_group() -> Result<SetupOutcome, String> {
    let access = input_access_status();
    if access == InputAccessStatus::Ok {
        return Ok(SetupOutcome::AlreadyActive);
    }
    let group_status = input_group_status();
    if group_status == InputGroupStatus::Active {
        if access == InputAccessStatus::NoGamepad {
            return Ok(SetupOutcome::AlreadyActive);
        }
        return Err(
            "Die Gruppe input ist bereits aktiv, aber der Zugriff auf die Gamepad-Geräte ist weiterhin verweigert. Bitte udev/uaccess/Seat-Berechtigungen prüfen; eine weitere Gruppenänderung hilft nicht."
                .to_owned(),
        );
    }
    if let Some(configured) = configured_groups() {
        if configured.iter().any(|group| group == "input") {
            return Ok(SetupOutcome::AddedNeedsRelogin);
        }
    }
    let user = current_username()?;
    let atomic = is_atomic_system();
    let bazzite = is_bazzite();
    if !input_group_defined() && !bazzite {
        return Err("Die Gruppe 'input' existiert auf diesem System nicht.".to_owned());
    }

    if bazzite && ujust_available() {
        run_ujust(&user)?;
    } else if atomic {
        return Err(
            "Auf diesem Fedora-Atomic-System bitte den offiziellen Bazzite-Weg verwenden: `ujust add-user-to-input-group add` (bzw. Bazzite Portal → Tweak System → Add input to user groups). Es wurden keine Dateien in /etc/group verändert."
                .to_owned(),
        );
    } else {
        if !input_group_defined() {
            return Err("Die Gruppe 'input' existiert auf diesem System nicht.".to_owned());
        }
        let command = vec![
            "usermod".to_owned(),
            "-aG".to_owned(),
            "input".to_owned(),
            user.clone(),
        ];
        run_privileged(&command, &format!("sudo usermod -aG input {user}"))?;
    }

    let configured = configured_groups().unwrap_or_default();
    if !configured.iter().any(|group| group == "input") {
        return Err(
            "Die Einrichtung wurde ohne Fehler beendet, aber die Gruppenmitgliedschaft konnte nicht verifiziert werden. Bitte `id -nG` prüfen und die Anleitung erneut ausführen."
                .to_owned(),
        );
    }
    if effective_groups()
        .unwrap_or_default()
        .iter()
        .any(|group| group == "input")
        && input_access_status() == InputAccessStatus::Ok
    {
        Ok(SetupOutcome::AlreadyActive)
    } else {
        Ok(SetupOutcome::AddedNeedsRelogin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_are_stable() {
        assert_eq!(
            InputGroupStatus::Active.label_key(),
            "permission-input-active"
        );
        assert!(InputGroupStatus::Active.is_active());
        assert!(!InputGroupStatus::Missing.is_active());
        assert_eq!(
            InputAccessStatus::PermissionDenied.label_key(),
            "permission-device-denied"
        );
        assert!(InputAccessStatus::Ok.is_ok());
        assert!(InputAccessStatus::PermissionDenied.needs_setup());
    }

    #[test]
    fn proc_parser_finds_gamepads_and_ignores_keyboards() {
        let sample = r#"I: Bus=0003 Vendor=045e Product=02fd Version=0110
N: Name="Microsoft X-Box One pad"
P: Phys=usb-0000:00:14.0-1/input0
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-1/input/input20
H: Handlers=js0 event20
B: PROP=0
B: EV=20000b

I: Bus=0011 Vendor=0001 Product=0001 Version=ab41
N: Name="AT Translated Set 2 keyboard"
P: Phys=isa0060/serio0/input0
S: Sysfs=/devices/platform/i8042/serio0/input/input3
H: Handlers=sysrq kbd event3 leds
B: PROP=0
"#;
        let devices = parse_input_devices(sample);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "Microsoft X-Box One pad");
        assert_eq!(devices[0].event_path, PathBuf::from("/dev/input/event20"));
        assert!(!devices[0].virtual_device);
    }

    #[test]
    fn virtual_gamepad_is_marked_virtual() {
        let sample = r#"N: Name="Steam Virtual Gamepad"
P: Phys=
S: Sysfs=/devices/virtual/input/input30
H: Handlers=js1 event30
"#;
        let devices = parse_input_devices(sample);
        assert_eq!(devices.len(), 1);
        assert!(devices[0].virtual_device);
    }

    #[test]
    fn access_classification_requires_a_readable_gamepad() {
        let mut device = GamepadDevice {
            event_path: PathBuf::from("/dev/input/event20"),
            name: "Pad".into(),
            phys: String::new(),
            virtual_device: false,
            readable: false,
            error: Some("Permission denied".into()),
        };
        assert_eq!(input_access_status_from(&[]), InputAccessStatus::NoGamepad);
        assert_eq!(
            input_access_status_from(&[device.clone()]),
            InputAccessStatus::PermissionDenied
        );
        device.readable = true;
        assert_eq!(input_access_status_from(&[device]), InputAccessStatus::Ok);
    }

    #[test]
    fn atomic_os_release_is_detected() {
        assert!(os_release_is_atomic("ID=bazzite\nVARIANT_ID=bazzite\n"));
        assert!(os_release_is_atomic("ID=fedora\nVARIANT_ID=silverblue\n"));
        assert!(!os_release_is_atomic("ID=manjaro\nVARIANT_ID=\n"));
        assert!(!os_release_is_atomic("ID=fedora\nVARIANT_ID=workstation\n"));
    }

    #[test]
    fn group_files_can_define_input_outside_etc_group() {
        let tmp = tempfile::tempdir().unwrap();
        let group = tmp.path().join("group");
        fs::write(&group, "wheel:x:10:user\ninput:x:994:user\n").unwrap();
        assert!(group_line_exists_in(&group, "input"));
        assert!(!group_line_exists_in(&group, "audio"));
    }
}

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use std::io;

const APP_NAME: &str = "autoclick";
const CONFIG_FILE: &str = ".autoclick";

#[derive(Clone, Debug)]
struct Config {
    enabled: bool,
    idle_ms: u64,
    poll_ms: u64,
    keyboard_guard: bool,
    button: MouseButton,
    max_clicks: Option<u64>,
    dry_run: bool,
}

#[derive(Clone, Copy, Debug)]
enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "left" | "1" => Some(Self::Left),
            "middle" | "2" => Some(Self::Middle),
            "right" | "3" => Some(Self::Right),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    fn mac_button(self) -> macos::CGMouseButton {
        match self {
            Self::Left => macos::CGMouseButton::Left,
            Self::Middle => macos::CGMouseButton::Center,
            Self::Right => macos::CGMouseButton::Right,
        }
    }

    #[cfg(target_os = "macos")]
    fn mac_events(self) -> (u32, u32) {
        match self {
            Self::Left => (
                macos::K_CG_EVENT_LEFT_MOUSE_DOWN,
                macos::K_CG_EVENT_LEFT_MOUSE_UP,
            ),
            Self::Middle => (
                macos::K_CG_EVENT_OTHER_MOUSE_DOWN,
                macos::K_CG_EVENT_OTHER_MOUSE_UP,
            ),
            Self::Right => (
                macos::K_CG_EVENT_RIGHT_MOUSE_DOWN,
                macos::K_CG_EVENT_RIGHT_MOUSE_UP,
            ),
        }
    }

    #[cfg(target_os = "windows")]
    fn windows_flags(self) -> (u32, u32) {
        match self {
            Self::Left => (windows::MOUSEEVENTF_LEFTDOWN, windows::MOUSEEVENTF_LEFTUP),
            Self::Middle => (
                windows::MOUSEEVENTF_MIDDLEDOWN,
                windows::MOUSEEVENTF_MIDDLEUP,
            ),
            Self::Right => (windows::MOUSEEVENTF_RIGHTDOWN, windows::MOUSEEVENTF_RIGHTUP),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_ms: 700,
            poll_ms: 50,
            keyboard_guard: true,
            button: MouseButton::Left,
            max_clicks: None,
            dry_run: false,
        }
    }
}

impl Config {
    fn load_or_create() -> Result<Self, String> {
        let path = config_path()?;
        if !path.exists() {
            fs::write(&path, Self::default_text())
                .map_err(|err| format!("failed to create {}: {}", path.display(), err))?;
        }

        let text = fs::read_to_string(&path)
            .map_err(|err| format!("failed to read {}: {}", path.display(), err))?;
        Self::parse(&text).map_err(|err| format!("{}: {}", path.display(), err))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut config = Self::default();
        for (index, raw_line) in text.lines().enumerate() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }

            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| format!("line {} must be key = value", index + 1))?;
            let key = key.trim();
            let value = value.trim();

            match key {
                "enabled" => config.enabled = parse_bool(value, index + 1)?,
                "idle_ms" => config.idle_ms = parse_u64(value, key, index + 1)?,
                "repeat_ms" => {
                    let _ = parse_u64(value, key, index + 1)?;
                }
                "poll_ms" => config.poll_ms = parse_u64(value, key, index + 1)?,
                "keyboard_guard" => config.keyboard_guard = parse_bool(value, index + 1)?,
                "button" => {
                    config.button = MouseButton::from_str(value).ok_or_else(|| {
                        format!("line {} has invalid button {}", index + 1, value)
                    })?;
                }
                "max_clicks" => {
                    config.max_clicks = match value.to_ascii_lowercase().as_str() {
                        "none" | "unlimited" | "" => None,
                        _ => Some(parse_u64(value, key, index + 1)?),
                    };
                }
                "dry_run" => config.dry_run = parse_bool(value, index + 1)?,
                _ => return Err(format!("line {} has unknown key {}", index + 1, key)),
            }
        }

        if config.poll_ms == 0 {
            return Err("poll_ms must be greater than 0".to_string());
        }
        if config.idle_ms < config.poll_ms {
            return Err("idle_ms must be greater than or equal to poll_ms".to_string());
        }

        Ok(config)
    }

    fn default_text() -> &'static str {
        "\
# autoclick configuration
# The app clicks once after the pointer moves, then remains still for idle_ms.
enabled = true
idle_ms = 700
poll_ms = 50
keyboard_guard = true
button = left
max_clicks = unlimited
dry_run = false
"
    }
}

trait MouseBackend {
    fn name(&self) -> &'static str;
    fn position(&mut self) -> Result<(i32, i32), String>;
    fn keyboard_activity(&mut self) -> Result<bool, String> {
        Ok(false)
    }
    fn click(&mut self, button: MouseButton) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
enum LoopAction {
    None,
    Click,
}

#[derive(Debug)]
enum StopState {
    WaitingForMouseMovement,
    WaitingForMouseStop,
}

impl StopState {
    fn update(&mut self, moved: bool, idle_elapsed: bool) -> LoopAction {
        // Mouse movement arms one click; only later mouse-idle time fires it.
        if moved {
            *self = Self::WaitingForMouseStop;
            return LoopAction::None;
        }

        match self {
            Self::WaitingForMouseMovement => LoopAction::None,
            Self::WaitingForMouseStop if idle_elapsed => {
                *self = Self::WaitingForMouseMovement;
                LoopAction::Click
            }
            Self::WaitingForMouseStop => LoopAction::None,
        }
    }
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn run_cli() -> Result<(), String> {
    let command = env::args().nth(1).unwrap_or_else(|| "run".to_string());
    match command.as_str() {
        "run" => run_daemon(),
        "install" => install_daemon(),
        "uninstall" => uninstall_daemon(),
        "config" => {
            let path = config_path()?;
            if !path.exists() {
                fs::write(&path, Config::default_text())
                    .map_err(|err| format!("failed to write {}: {}", path.display(), err))?;
            }
            println!("{}", path.display());
            Ok(())
        }
        "help" | "-h" | "--help" => {
            print_help();
            Ok(())
        }
        _ => Err(format!("unknown command {command}; run `{APP_NAME} help`")),
    }
}

fn run_daemon() -> Result<(), String> {
    let config = Config::load_or_create()?;
    if !config.enabled {
        eprintln!("autoclick disabled in {}", config_path()?.display());
        return Ok(());
    }

    let mut backend = platform_backend()?;
    eprintln!("autoclick using {} backend", backend.name());

    let mut last_pos = wait_until_quiet(&mut *backend, config.poll_ms, config.idle_ms)?;
    let mut last_move = Instant::now();
    let mut stop_state = StopState::WaitingForMouseMovement;
    let mut clicks = 0_u64;

    loop {
        thread::sleep(Duration::from_millis(config.poll_ms));
        if config.keyboard_guard && backend.keyboard_activity()? {
            stop_state = StopState::WaitingForMouseMovement;
            continue;
        }

        let pos = backend.position()?;
        if pos != last_pos {
            last_pos = pos;
            last_move = Instant::now();
            let _ = stop_state.update(true, false);
            continue;
        }

        let idle_elapsed = last_move.elapsed() >= Duration::from_millis(config.idle_ms);
        if stop_state.update(false, idle_elapsed) != LoopAction::Click {
            continue;
        }

        if config.dry_run {
            eprintln!("dry_run click at {},{}", pos.0, pos.1);
        } else {
            backend.click(config.button)?;
        }

        clicks += 1;
        if config.max_clicks.is_some_and(|max| clicks >= max) {
            return Ok(());
        }
    }
}

fn wait_until_quiet(
    backend: &mut dyn MouseBackend,
    poll_ms: u64,
    idle_ms: u64,
) -> Result<(i32, i32), String> {
    let mut last_pos = backend.position()?;
    let mut last_move = Instant::now();

    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        let pos = backend.position()?;
        if pos != last_pos {
            last_pos = pos;
            last_move = Instant::now();
            continue;
        }

        if last_move.elapsed() >= Duration::from_millis(idle_ms) {
            return Ok(last_pos);
        }
    }
}

fn print_help() {
    println!(
        "\
{APP_NAME}

Commands:
  run        Run the autoclick loop, reading ~/.autoclick
  install    Install and start the background service
  uninstall  Stop and remove the background service
  config     Create ~/.autoclick if needed and print its path
  help       Show this help
"
    );
}

fn parse_bool(value: &str, line: usize) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" => Ok(false),
        _ => Err(format!("line {line} must be a boolean")),
    }
}

fn parse_u64(value: &str, key: &str, line: usize) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("line {line} has invalid integer for {key}"))
}

fn config_path() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("AUTOCLICK_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    home_dir().map(|home| home.join(CONFIG_FILE))
}

fn home_dir() -> Result<PathBuf, String> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| format!("{key} is not set"))
}

fn current_exe_string() -> Result<String, String> {
    env::current_exe()
        .map_err(|err| format!("failed to locate current executable: {err}"))?
        .into_os_string()
        .into_string()
        .map_err(|path| format!("executable path is not valid UTF-8: {:?}", path))
}

#[cfg(target_os = "linux")]
fn linux_install_config_path() -> Result<PathBuf, String> {
    if let Some(config) = env::var_os("AUTOCLICK_CONFIG") {
        return Ok(PathBuf::from(config));
    }

    if let Some(user) = env::var_os("SUDO_USER").and_then(|user| user.into_string().ok()) {
        if user != "root" {
            let passwd = fs::read_to_string("/etc/passwd")
                .map_err(|err| format!("failed to read /etc/passwd: {err}"))?;
            for line in passwd.lines() {
                let mut fields = line.split(':');
                if fields.next() != Some(user.as_str()) {
                    continue;
                }
                let home = fields
                    .nth(4)
                    .ok_or_else(|| format!("missing home directory for {user} in /etc/passwd"))?;
                return Ok(PathBuf::from(home).join(CONFIG_FILE));
            }
            return Err(format!("could not find {user} in /etc/passwd"));
        }
    }

    config_path()
}

#[cfg(target_os = "linux")]
fn platform_backend() -> Result<Box<dyn MouseBackend>, String> {
    Ok(Box::new(linux::LinuxInputBackend::open()?))
}

#[cfg(target_os = "macos")]
fn platform_backend() -> Result<Box<dyn MouseBackend>, String> {
    Ok(Box::new(macos::MacBackend))
}

#[cfg(target_os = "windows")]
fn platform_backend() -> Result<Box<dyn MouseBackend>, String> {
    Ok(Box::new(windows::WindowsBackend))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_backend() -> Result<Box<dyn MouseBackend>, String> {
    Err("unsupported operating system".to_string())
}

#[cfg(target_os = "linux")]
fn install_daemon() -> Result<(), String> {
    let exe = current_exe_string()?;
    let config = linux_install_config_path()?;
    if !config.exists() {
        fs::write(&config, Config::default_text())
            .map_err(|err| format!("failed to create {}: {}", config.display(), err))?;
    }
    let unit_dir = PathBuf::from("/etc/systemd/system");
    fs::create_dir_all(&unit_dir)
        .map_err(|err| format!("failed to create {}: {}", unit_dir.display(), err))?;
    let unit_path = unit_dir.join(format!("{APP_NAME}.service"));
    let unit = format!(
        "\
[Unit]
Description=Autoclick when the mouse stops
After=multi-user.target

[Service]
Type=simple
ExecStart={exe} run
Restart=always
RestartSec=2
Environment=AUTOCLICK_CONFIG={config_path}

[Install]
WantedBy=multi-user.target
",
        config_path = config.display()
    );
    fs::write(&unit_path, unit)
        .map_err(|err| format!("failed to write {}: {}", unit_path.display(), err))?;
    run_command("systemctl", &["daemon-reload"])?;
    run_command(
        "systemctl",
        &["enable", "--now", &format!("{APP_NAME}.service")],
    )?;
    println!("installed {}", unit_path.display());
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall_daemon() -> Result<(), String> {
    let service = format!("{APP_NAME}.service");
    let _ = run_command("systemctl", &["disable", "--now", &service]);
    let unit_path = PathBuf::from("/etc/systemd/system").join(service);
    match fs::remove_file(&unit_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to remove {}: {}", unit_path.display(), err)),
    }
    let _ = run_command("systemctl", &["daemon-reload"]);
    println!("uninstalled {}", unit_path.display());
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_daemon() -> Result<(), String> {
    let exe = current_exe_string()?;
    let launch_dir = home_dir()?.join("Library/LaunchAgents");
    fs::create_dir_all(&launch_dir)
        .map_err(|err| format!("failed to create {}: {}", launch_dir.display(), err))?;
    let plist_path = launch_dir.join("dev.autoclick.autoclick.plist");
    let plist = format!(
        "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
  <key>Label</key><string>dev.autoclick.autoclick</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict>
</plist>
"
    );
    fs::write(&plist_path, plist)
        .map_err(|err| format!("failed to write {}: {}", plist_path.display(), err))?;
    run_command(
        "launchctl",
        &["unload", plist_path.to_str().unwrap_or_default()],
    )
    .ok();
    run_command(
        "launchctl",
        &["load", "-w", plist_path.to_str().unwrap_or_default()],
    )?;
    println!("installed {}", plist_path.display());
    println!("macOS must grant Accessibility permission to this executable.");
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall_daemon() -> Result<(), String> {
    let plist_path = home_dir()?.join("Library/LaunchAgents/dev.autoclick.autoclick.plist");
    run_command(
        "launchctl",
        &["unload", plist_path.to_str().unwrap_or_default()],
    )
    .ok();
    match fs::remove_file(&plist_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to remove {}: {}",
                plist_path.display(),
                err
            ));
        }
    }
    println!("uninstalled {}", plist_path.display());
    Ok(())
}

#[cfg(target_os = "windows")]
fn install_daemon() -> Result<(), String> {
    let exe = current_exe_string()?;
    let task = format!(r#""{}" run"#, exe);
    run_command(
        "schtasks",
        &[
            "/Create", "/TN", APP_NAME, "/TR", &task, "/SC", "ONLOGON", "/RL", "LIMITED", "/F",
        ],
    )?;
    run_command("schtasks", &["/Run", "/TN", APP_NAME])?;
    println!("installed Windows scheduled task {APP_NAME}");
    Ok(())
}

#[cfg(target_os = "windows")]
fn uninstall_daemon() -> Result<(), String> {
    let _ = run_command("schtasks", &["/End", "/TN", APP_NAME]);
    run_command("schtasks", &["/Delete", "/TN", APP_NAME, "/F"])?;
    println!("uninstalled Windows scheduled task {APP_NAME}");
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn install_daemon() -> Result<(), String> {
    Err("daemon install is unsupported on this operating system".to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn uninstall_daemon() -> Result<(), String> {
    Err("daemon uninstall is unsupported on this operating system".to_string())
}

fn run_command(program: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|err| format!("failed to run {program}: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MouseBackend, MouseButton};
    use std::ffi::{CString, c_char, c_int, c_ulong, c_void};
    use std::fs;
    use std::mem;
    use std::path::{Path, PathBuf};

    const O_RDONLY: c_int = 0;
    const O_WRONLY: c_int = 1;
    const O_NONBLOCK: c_int = 0o4000;
    const O_CLOEXEC: c_int = 0o2000000;

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const EV_REL: u16 = 0x02;
    const EV_ABS: u16 = 0x03;
    const SYN_REPORT: u16 = 0;
    const REL_X: u16 = 0x00;
    const REL_Y: u16 = 0x01;
    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const KEY_A: u16 = 0x1e;
    const KEY_Z: u16 = 0x2c;
    const KEY_LEFTALT: u16 = 0x38;
    const KEY_RIGHTALT: u16 = 0x64;
    const KEY_TAB: u16 = 0x0f;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BUS_USB: u16 = 0x03;

    const UI_DEV_CREATE: c_ulong = io('U', 1);
    const UI_DEV_DESTROY: c_ulong = io('U', 2);
    const UI_SET_EVBIT: c_ulong = iow::<c_int>('U', 100);
    const UI_SET_KEYBIT: c_ulong = iow::<c_int>('U', 101);

    const IOC_NRBITS: c_ulong = 8;
    const IOC_TYPEBITS: c_ulong = 8;
    const IOC_SIZEBITS: c_ulong = 14;
    const IOC_NRSHIFT: c_ulong = 0;
    const IOC_TYPESHIFT: c_ulong = IOC_NRSHIFT + IOC_NRBITS;
    const IOC_SIZESHIFT: c_ulong = IOC_TYPESHIFT + IOC_TYPEBITS;
    const IOC_DIRSHIFT: c_ulong = IOC_SIZESHIFT + IOC_SIZEBITS;
    const IOC_NONE: c_ulong = 0;
    const IOC_WRITE: c_ulong = 1;
    const IOC_READ: c_ulong = 2;

    const fn ioc(dir: c_ulong, kind: char, nr: c_ulong, size: c_ulong) -> c_ulong {
        (dir << IOC_DIRSHIFT)
            | ((kind as c_ulong) << IOC_TYPESHIFT)
            | (nr << IOC_NRSHIFT)
            | (size << IOC_SIZESHIFT)
    }

    const fn io(kind: char, nr: c_ulong) -> c_ulong {
        ioc(IOC_NONE, kind, nr, 0)
    }

    const fn iow<T>(kind: char, nr: c_ulong) -> c_ulong {
        ioc(IOC_WRITE, kind, nr, mem::size_of::<T>() as c_ulong)
    }

    const fn eviocgbit(event_type: u16, len: usize) -> c_ulong {
        ioc(IOC_READ, 'E', 0x20 + event_type as c_ulong, len as c_ulong)
    }

    unsafe extern "C" {
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TimeVal {
        tv_sec: isize,
        tv_usec: isize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct InputEvent {
        time: TimeVal,
        kind: u16,
        code: u16,
        value: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UInputUserDev {
        name: [u8; 80],
        id: InputId,
        ff_effects_max: u32,
        absmax: [i32; 64],
        absmin: [i32; 64],
        absfuzz: [i32; 64],
        absflat: [i32; 64],
    }

    pub struct LinuxInputBackend {
        inputs: Vec<InputDevice>,
        keyboard_inputs: Vec<InputDevice>,
        output: UInputDevice,
        movement: i64,
    }

    struct InputDevice {
        fd: Fd,
        path: PathBuf,
    }

    struct UInputDevice {
        fd: Fd,
    }

    struct Fd(c_int);

    impl LinuxInputBackend {
        pub fn open() -> Result<Self, String> {
            let inputs = open_pointer_devices()?;
            let keyboard_inputs = open_keyboard_devices()?;
            let output = UInputDevice::open()?;
            eprintln!("watching {} pointer input device(s)", inputs.len());
            eprintln!(
                "watching {} keyboard guard device(s)",
                keyboard_inputs.len()
            );
            Ok(Self {
                inputs,
                keyboard_inputs,
                output,
                movement: 0,
            })
        }
    }

    impl MouseBackend for LinuxInputBackend {
        fn name(&self) -> &'static str {
            "linux-evdev-uinput"
        }

        fn position(&mut self) -> Result<(i32, i32), String> {
            for input in &self.inputs {
                self.movement += drain_movement(input.fd.0, &input.path)?;
            }
            let clamped = self.movement.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            Ok((clamped, 0))
        }

        fn keyboard_activity(&mut self) -> Result<bool, String> {
            let mut activity = false;
            for input in &self.keyboard_inputs {
                activity |= drain_keyboard_activity(input.fd.0, &input.path)?;
            }
            Ok(activity)
        }

        fn click(&mut self, button: MouseButton) -> Result<(), String> {
            self.output.click(button)
        }
    }

    impl UInputDevice {
        fn open() -> Result<Self, String> {
            let fd = open_fd(Path::new("/dev/uinput"), O_WRONLY | O_NONBLOCK | O_CLOEXEC)?;
            set_bit(fd.0, UI_SET_EVBIT, EV_KEY)?;
            set_bit(fd.0, UI_SET_KEYBIT, BTN_LEFT)?;
            set_bit(fd.0, UI_SET_KEYBIT, BTN_RIGHT)?;
            set_bit(fd.0, UI_SET_KEYBIT, BTN_MIDDLE)?;

            let mut dev = UInputUserDev {
                name: [0; 80],
                id: InputId {
                    bustype: BUS_USB,
                    vendor: 0x1209,
                    product: 0xaca1,
                    version: 1,
                },
                ff_effects_max: 0,
                absmax: [0; 64],
                absmin: [0; 64],
                absfuzz: [0; 64],
                absflat: [0; 64],
            };
            let name = b"autoclick virtual mouse";
            dev.name[..name.len()].copy_from_slice(name);
            write_all(
                fd.0,
                (&dev as *const UInputUserDev).cast(),
                mem::size_of::<UInputUserDev>(),
            )?;

            let rc = unsafe { ioctl(fd.0, UI_DEV_CREATE) };
            if rc < 0 {
                return Err("UI_DEV_CREATE failed for /dev/uinput".to_string());
            }

            Ok(Self { fd })
        }

        fn click(&mut self, button: MouseButton) -> Result<(), String> {
            let code = match button {
                MouseButton::Left => BTN_LEFT,
                MouseButton::Middle => BTN_MIDDLE,
                MouseButton::Right => BTN_RIGHT,
            };
            emit(self.fd.0, EV_KEY, code, 1)?;
            emit(self.fd.0, EV_SYN, SYN_REPORT, 0)?;
            emit(self.fd.0, EV_KEY, code, 0)?;
            emit(self.fd.0, EV_SYN, SYN_REPORT, 0)
        }
    }

    impl Drop for UInputDevice {
        fn drop(&mut self) {
            unsafe {
                let _ = ioctl(self.fd.0, UI_DEV_DESTROY);
            }
        }
    }

    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe {
                let _ = close(self.0);
            }
        }
    }

    fn open_pointer_devices() -> Result<Vec<InputDevice>, String> {
        let entries = fs::read_dir("/dev/input")
            .map_err(|err| format!("failed to read /dev/input: {err}"))?;
        let mut pointer_devices = Vec::new();
        let mut unreadable = 0_usize;

        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.starts_with("event") {
                continue;
            }

            let Ok(fd) = open_fd(&path, O_RDONLY | O_NONBLOCK | O_CLOEXEC) else {
                unreadable += 1;
                continue;
            };

            if is_pointer_device(fd.0) {
                pointer_devices.push(InputDevice { fd, path });
            }
        }

        if !pointer_devices.is_empty() {
            return Ok(pointer_devices);
        }

        if unreadable > 0 {
            Err("no readable pointer /dev/input/event* devices; run as root or add udev permissions".to_string())
        } else {
            Err("no pointer /dev/input/event* devices found".to_string())
        }
    }

    fn open_keyboard_devices() -> Result<Vec<InputDevice>, String> {
        let entries = fs::read_dir("/dev/input")
            .map_err(|err| format!("failed to read /dev/input: {err}"))?;
        let mut keyboard_devices = Vec::new();

        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.starts_with("event") {
                continue;
            }

            let Ok(fd) = open_fd(&path, O_RDONLY | O_NONBLOCK | O_CLOEXEC) else {
                continue;
            };

            if is_keyboard_device(fd.0) {
                keyboard_devices.push(InputDevice { fd, path });
            }
        }

        Ok(keyboard_devices)
    }

    fn is_pointer_device(fd: c_int) -> bool {
        let mut ev_bits = [0_u8; 8];
        if ioctl_read(fd, eviocgbit(0, ev_bits.len()), &mut ev_bits).is_err() {
            return false;
        }

        let has_rel = bit_set(&ev_bits, EV_REL);
        let has_abs = bit_set(&ev_bits, EV_ABS);
        let has_key = bit_set(&ev_bits, EV_KEY);

        let rel_pointer = if has_rel {
            let mut rel_bits = [0_u8; 8];
            ioctl_read(fd, eviocgbit(EV_REL, rel_bits.len()), &mut rel_bits).is_ok()
                && bit_set(&rel_bits, REL_X)
                && bit_set(&rel_bits, REL_Y)
        } else {
            false
        };

        let abs_pointer = if has_abs {
            let mut abs_bits = [0_u8; 16];
            ioctl_read(fd, eviocgbit(EV_ABS, abs_bits.len()), &mut abs_bits).is_ok()
                && bit_set(&abs_bits, ABS_X)
                && bit_set(&abs_bits, ABS_Y)
        } else {
            false
        };

        let has_mouse_button = if has_key {
            let mut key_bits = [0_u8; 96];
            ioctl_read(fd, eviocgbit(EV_KEY, key_bits.len()), &mut key_bits).is_ok()
                && (bit_set(&key_bits, BTN_LEFT)
                    || bit_set(&key_bits, BTN_RIGHT)
                    || bit_set(&key_bits, BTN_MIDDLE))
        } else {
            false
        };

        (rel_pointer || abs_pointer) && has_mouse_button
    }

    fn is_keyboard_device(fd: c_int) -> bool {
        let mut ev_bits = [0_u8; 8];
        if ioctl_read(fd, eviocgbit(0, ev_bits.len()), &mut ev_bits).is_err()
            || !bit_set(&ev_bits, EV_KEY)
        {
            return false;
        }

        let mut key_bits = [0_u8; 96];
        if ioctl_read(fd, eviocgbit(EV_KEY, key_bits.len()), &mut key_bits).is_err() {
            return false;
        }

        bit_set(&key_bits, KEY_TAB)
            || bit_set(&key_bits, KEY_LEFTALT)
            || bit_set(&key_bits, KEY_RIGHTALT)
            || (bit_set(&key_bits, KEY_A) && bit_set(&key_bits, KEY_Z))
    }

    fn drain_movement(fd: c_int, path: &Path) -> Result<i64, String> {
        let mut total = 0_i64;
        loop {
            let mut events = [InputEvent::default(); 32];
            let byte_len = mem::size_of_val(&events);
            let read_len = unsafe { read(fd, events.as_mut_ptr().cast(), byte_len) };
            if read_len < 0 {
                return Ok(total);
            }
            if read_len == 0 {
                return Ok(total);
            }

            let count = read_len as usize / mem::size_of::<InputEvent>();
            if count == 0 {
                return Err(format!("short read from {}", path.display()));
            }

            for event in &events[..count] {
                total += pointer_motion_delta(event);
            }

            if read_len as usize != byte_len {
                return Ok(total);
            }
        }
    }

    fn drain_keyboard_activity(fd: c_int, path: &Path) -> Result<bool, String> {
        let mut activity = false;
        loop {
            let mut events = [InputEvent::default(); 32];
            let byte_len = mem::size_of_val(&events);
            let read_len = unsafe { read(fd, events.as_mut_ptr().cast(), byte_len) };
            if read_len < 0 {
                return Ok(activity);
            }
            if read_len == 0 {
                return Ok(activity);
            }

            let count = read_len as usize / mem::size_of::<InputEvent>();
            if count == 0 {
                return Err(format!("short read from {}", path.display()));
            }

            for event in &events[..count] {
                activity |= keyboard_filter(event);
            }

            if read_len as usize != byte_len {
                return Ok(activity);
            }
        }
    }

    fn pointer_motion_delta(event: &InputEvent) -> i64 {
        if event.value == 0 {
            return 0;
        }

        match (event.kind, event.code) {
            (EV_REL, REL_X | REL_Y) => event.value.abs() as i64,
            (EV_ABS, ABS_X | ABS_Y) => 1,
            _ => 0,
        }
    }

    fn keyboard_filter(event: &InputEvent) -> bool {
        event.kind == EV_KEY && event.value != 0 && event.code < BTN_LEFT
    }

    fn emit(fd: c_int, kind: u16, code: u16, value: i32) -> Result<(), String> {
        let event = InputEvent {
            time: TimeVal::default(),
            kind,
            code,
            value,
        };
        write_all(
            fd,
            (&event as *const InputEvent).cast(),
            mem::size_of::<InputEvent>(),
        )
    }

    fn set_bit(fd: c_int, request: c_ulong, bit: u16) -> Result<(), String> {
        let rc = unsafe { ioctl(fd, request, bit as c_int) };
        if rc < 0 {
            Err(format!("uinput ioctl failed for bit {bit}"))
        } else {
            Ok(())
        }
    }

    fn ioctl_read(fd: c_int, request: c_ulong, buffer: &mut [u8]) -> Result<(), String> {
        let rc = unsafe { ioctl(fd, request, buffer.as_mut_ptr()) };
        if rc < 0 {
            Err("input capability ioctl failed".to_string())
        } else {
            Ok(())
        }
    }

    fn open_fd(path: &Path, flags: c_int) -> Result<Fd, String> {
        let path_string = path
            .to_str()
            .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))?;
        let c_path = CString::new(path_string).map_err(|err| err.to_string())?;
        let fd = unsafe { open(c_path.as_ptr(), flags) };
        if fd < 0 {
            Err(format!("failed to open {}", path.display()))
        } else {
            Ok(Fd(fd))
        }
    }

    fn write_all(fd: c_int, pointer: *const c_void, len: usize) -> Result<(), String> {
        let written = unsafe { write(fd, pointer, len) };
        if written == len as isize {
            Ok(())
        } else if written < 0 {
            Err("write failed".to_string())
        } else {
            Err("short write".to_string())
        }
    }

    fn bit_set(bits: &[u8], bit: u16) -> bool {
        let index = bit as usize / 8;
        let mask = 1_u8 << (bit % 8);
        bits.get(index).is_some_and(|byte| byte & mask != 0)
    }

    #[cfg(test)]
    mod tests {
        use super::{
            EV_KEY, EV_REL, InputEvent, KEY_LEFTALT, KEY_TAB, REL_X, keyboard_filter,
            pointer_motion_delta,
        };

        #[test]
        fn keyboard_events_do_not_count_as_pointer_motion() {
            let event = InputEvent {
                kind: EV_KEY,
                code: KEY_TAB,
                value: 1,
                ..InputEvent::default()
            };

            assert_eq!(pointer_motion_delta(&event), 0);
            assert!(keyboard_filter(&event));
        }

        #[test]
        fn alt_events_are_keyboard_filter_events() {
            let event = InputEvent {
                kind: EV_KEY,
                code: KEY_LEFTALT,
                value: 1,
                ..InputEvent::default()
            };

            assert_eq!(pointer_motion_delta(&event), 0);
            assert!(keyboard_filter(&event));
        }

        #[test]
        fn pointer_motion_counts_as_pointer_motion() {
            let event = InputEvent {
                kind: EV_REL,
                code: REL_X,
                value: 8,
                ..InputEvent::default()
            };

            assert_eq!(pointer_motion_delta(&event), 8);
            assert!(!keyboard_filter(&event));
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{MouseBackend, MouseButton};
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGPoint {
        x: f64,
        y: f64,
    }

    pub type CGEventRef = *mut c_void;

    #[repr(u32)]
    #[derive(Clone, Copy)]
    pub enum CGMouseButton {
        Left = 0,
        Right = 1,
        Center = 2,
    }

    pub const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    pub const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    pub const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    pub const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    pub const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_HID_EVENT_TAP: u32 = 0;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const c_void) -> CGEventRef;
        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: CGMouseButton,
        ) -> CGEventRef;
        fn CGEventPost(tap: u32, event: CGEventRef);
        fn CFRelease(cf: *const c_void);
    }

    pub struct MacBackend;

    impl MouseBackend for MacBackend {
        fn name(&self) -> &'static str {
            "coregraphics"
        }

        fn position(&mut self) -> Result<(i32, i32), String> {
            unsafe {
                let event = CGEventCreate(std::ptr::null());
                if event.is_null() {
                    return Err(
                        "CGEventCreate failed; Accessibility permission may be missing".to_string(),
                    );
                }
                let point = CGEventGetLocation(event);
                CFRelease(event.cast());
                Ok((point.x.round() as i32, point.y.round() as i32))
            }
        }

        fn click(&mut self, button: MouseButton) -> Result<(), String> {
            let point = self.position()?;
            let point = CGPoint {
                x: point.0 as f64,
                y: point.1 as f64,
            };
            let (down, up) = button.mac_events();
            unsafe {
                let down_event =
                    CGEventCreateMouseEvent(std::ptr::null(), down, point, button.mac_button());
                let up_event =
                    CGEventCreateMouseEvent(std::ptr::null(), up, point, button.mac_button());
                if down_event.is_null() || up_event.is_null() {
                    return Err(
                        "CGEventCreateMouseEvent failed; Accessibility permission may be missing"
                            .to_string(),
                    );
                }
                CGEventPost(K_CG_HID_EVENT_TAP, down_event);
                CGEventPost(K_CG_HID_EVENT_TAP, up_event);
                CFRelease(down_event.cast());
                CFRelease(up_event.cast());
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{MouseBackend, MouseButton};

    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct INPUT {
        r#type: u32,
        data: MOUSEINPUT,
    }

    #[repr(C)]
    struct MOUSEINPUT {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    const INPUT_MOUSE: u32 = 0;
    pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(point: *mut POINT) -> i32;
        fn SendInput(count: u32, inputs: *const INPUT, size: i32) -> u32;
    }

    pub struct WindowsBackend;

    impl MouseBackend for WindowsBackend {
        fn name(&self) -> &'static str {
            "user32"
        }

        fn position(&mut self) -> Result<(i32, i32), String> {
            let mut point = POINT { x: 0, y: 0 };
            let ok = unsafe { GetCursorPos(&mut point) };
            if ok == 0 {
                Err("GetCursorPos failed".to_string())
            } else {
                Ok((point.x, point.y))
            }
        }

        fn click(&mut self, button: MouseButton) -> Result<(), String> {
            let (down, up) = button.windows_flags();
            let inputs = [mouse_input(down), mouse_input(up)];
            let sent = unsafe {
                SendInput(
                    inputs.len() as u32,
                    inputs.as_ptr(),
                    std::mem::size_of::<INPUT>() as i32,
                )
            };
            if sent != inputs.len() as u32 {
                Err("SendInput failed".to_string())
            } else {
                Ok(())
            }
        }
    }

    fn mouse_input(flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            data: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouse_data: 0,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LoopAction, StopState};

    #[test]
    fn movement_only_arms_clicking() {
        let mut state = StopState::WaitingForMouseMovement;

        assert_eq!(state.update(true, false), LoopAction::None);
        assert_eq!(state.update(true, true), LoopAction::None);
    }

    #[test]
    fn click_happens_once_after_idle() {
        let mut state = StopState::WaitingForMouseMovement;

        assert_eq!(state.update(true, false), LoopAction::None);
        assert_eq!(state.update(false, false), LoopAction::None);
        assert_eq!(state.update(false, true), LoopAction::Click);
        assert_eq!(state.update(false, true), LoopAction::None);
    }
}

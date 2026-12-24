//! The few things that need Linux itself. `../native.rs` offers the same on Windows.
use std::{
    fs,
    io::Result,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Everything Charlotte keeps, with the engine's own data in a folder inside.
pub fn data_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|path| path.is_absolute());
    let data = data.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    Some(data.join("charlotte"))
}

/// The user's folder for downloads, which can have a name in any language.
pub fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let config = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    let text = fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    named_dir(&text, &home).filter(|path| path.is_dir()).unwrap_or_else(|| home.join("Downloads"))
}

/// The line for downloads in the file that says where a user's folders are.
fn named_dir(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text.lines().find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?.trim_matches('"');
    Some(value.strip_prefix("$HOME/").map_or_else(|| value.into(), |rest| home.join(rest)))
}

/// Waits until another program has closed, but no longer than ten seconds.
pub fn wait_for_exit(process: u32) {
    let (start, place) = (Instant::now(), format!("/proc/{process}"));
    // Other windows may still use the engine of this same program.
    while process != 0
        && process != std::process::id()
        && Path::new(&place).exists()
        && start.elapsed() < Duration::from_secs(10)
    {
        thread::sleep(Duration::from_millis(50));
    }
}

/// A crash must not write the pages and passwords in memory to a file. That also takes long, and the page would seem to hang.
pub fn keep_no_dumps() {
    unsafe extern "C" {
        fn setrlimit(resource: i32, limits: *const [u64; 2]) -> i32;
    }
    const CORE: i32 = 4;
    // Zero still hands them to a program that collects them, one byte doesn't. See `do_coredump` in the kernel.
    unsafe { setrlimit(CORE, &[1, 1]) };
}

/// Has the system's allocator give back what pages no longer need. It keeps a lot otherwise: YouTube took 480 MB instead of
/// 215. Has to run first in every process of the engine.
pub fn save_memory() {
    unsafe extern "C" {
        fn mallopt(option: i32, value: i32) -> i32;
    }
    // From malloc.h.
    const TRIM_THRESHOLD: i32 = -1;
    const MMAP_THRESHOLD: i32 = -3;
    const MMAP_MAX: i32 = -4;
    const ARENA_MAX: i32 = -8;
    // Linux allows about 65,000 mappings per process, and the page's scripts need some too.
    for (option, value) in [(ARENA_MAX, 2), (TRIM_THRESHOLD, 64 << 10), (MMAP_THRESHOLD, 32 << 10), (MMAP_MAX, 20_000)]
    {
        unsafe { mallopt(option, value) };
    }
}

/// How much of the memory is in use, in percent.
pub fn memory_load() -> u32 {
    load(&fs::read_to_string("/proc/meminfo").unwrap_or_default()).unwrap_or(0)
}

fn load(meminfo: &str) -> Option<u32> {
    let amount = |name| {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<u64>().ok()
    };
    let (total, free) = (amount("MemTotal:")?, amount("MemAvailable:")?);
    u32::try_from(total.saturating_sub(free) * 100 / total.max(1)).ok()
}

/// Has nobody touched the mouse or keyboard for this long?
// shortcut: every desktop tells this in its own way, so the answer is no, and an update waits for a click on its button. Ask
// GNOME, KDE and Cinnamon if people don't notice that button.
pub fn is_away(after: Duration) -> bool {
    after.is_zero()
}

/// A name that starts with a dot is all it takes here.
pub fn hide_file(_path: &Path) {}

/// Starts a program that has nothing to do with this one any more.
fn start(program: &str, args: &[&std::ffi::OsStr]) -> Result<()> {
    let mut child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
    thread::spawn(move || child.wait()); // Or it would stay in the list of processes.
    Ok(())
}

/// Opens a file or an address with the program that the desktop uses for it, like a double-click.
pub fn open(what: &std::ffi::OsStr) -> Result<()> {
    start("xdg-open", &[what])
}

/// Shows a file in the file manager.
pub fn show_in_folder(path: &Path) -> Result<()> {
    let shown = Command::new("dbus-send")
        .args(["--session", "--print-reply", "--reply-timeout=3000", "--dest=org.freedesktop.FileManager1"])
        .args(["/org/freedesktop/FileManager1", "org.freedesktop.FileManager1.ShowItems"])
        .arg(format!("array:string:{}", file_url(path)))
        .arg("string:")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match (shown, path.parent()) {
        (Ok(status), _) if status.success() => Ok(()),
        (_, Some(folder)) => open(folder.as_os_str()), // Not every file manager can point at a file.
        _ => Ok(()),
    }
}

const ENTRY: &str = "charlotte.desktop";

/// Whether links from other programs open in Charlotte.
pub fn is_default() -> bool {
    let answer = Command::new("xdg-settings").args(["get", "default-web-browser"]).stderr(Stdio::null()).output();
    answer.is_ok_and(|answer| String::from_utf8_lossy(&answer.stdout).trim() == ENTRY)
}

pub fn make_default() -> crate::AnyResult {
    let done = Command::new("xdg-settings").args(["set", "default-web-browser", ENTRY]).status();
    if done.is_ok_and(|status| status.success()) && is_default() {
        return Ok(());
    }
    Err("That didn't work. Choose Charlotte under Default Applications in your system's settings.".into())
}

pub fn file_url(path: &Path) -> String {
    let encode = |b: &u8| match b {
        b'/' | b'.' | b'-' | b'_' => char::from(*b).to_string(),
        b if b.is_ascii_alphanumeric() => char::from(*b).to_string(),
        b => format!("%{b:02X}"),
    };
    format!("file://{}", path.as_os_str().as_bytes().iter().map(encode).collect::<String>())
}

/// Packages and programs carry no signature that says who made them.
pub fn is_signed(_path: &Path) -> bool {
    false
}

pub fn show_error(message: &str) {
    eprintln!("{message}");
    let title = "Charlotte can't start";
    let _ = Command::new("zenity")
        .args(["--error", "--no-markup", "--title", title, "--text", message])
        .status()
        .or_else(|_| Command::new("kdialog").args(["--title", title, "--error", message]).status());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_system_files() {
        assert_eq!(load("MemTotal:  1000 kB\nMemFree:  5 kB\nMemAvailable:   250 kB\n"), Some(75));
        assert_eq!(load(""), None);
        let home = Path::new("/home/me");
        assert_eq!(named_dir("# hi\nXDG_DOWNLOAD_DIR=\"$HOME/Hämtat\"\n", home), Some("/home/me/Hämtat".into()));
        assert_eq!(named_dir("XDG_DOWNLOAD_DIR=\"/data\"", home), Some("/data".into()));
        assert_eq!(named_dir("XDG_MUSIC_DIR=\"/data\"", home), None);
        assert_eq!(file_url(Path::new("/a b/c,d.txt")), "file:///a%20b/c%2Cd.txt");
    }
}

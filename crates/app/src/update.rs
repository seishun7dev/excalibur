// The green download icon: gets the newest app from GitHub, puts it in this app's place and
// restarts. The server tells the newest version and the files' SHA-256 (Render setting LATEST),
// so a changed file on GitHub alone is refused. The old app stays beside the new one until the
// new one has run for a moment.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use protocol::Update;
use sha2::{Digest, Sha256};

const RELEASES: &str = "https://github.com/seishun7dev/excalibur/releases/download";
const FILE: &str = if cfg!(windows) { "Excalibur.exe" } else { "Excalibur-mac.zip" };

#[derive(Clone, Copy, PartialEq)]
pub enum Step {
    Offered,
    Loading,
    /// The new app is in place: only the restart is left.
    Ready,
}

/// Downloads and installs `update`. Gives the path to start. After an error this app is as before.
pub fn install(update: &Update) -> Result<PathBuf, String> {
    let app = installed_app()?;
    let folder = beside(&app, "update");
    std::fs::remove_dir_all(&folder).ok(); // from a broken try
    std::fs::create_dir(&folder).map_err(|e| format!("This folder cannot be changed ({e})."))?;
    let result = download(update, &folder).and_then(|file| put_in_place(&file, &folder, &app));
    std::fs::remove_dir_all(&folder).ok();
    result.map(|()| app)
}

/// Deletes the app from before an update, once this one has run for a moment.
pub fn delete_old() {
    let Ok(app) = installed_app() else { return };
    let old = beside(&app, "old");
    if old.exists() {
        std::thread::sleep(Duration::from_secs(10));
        remove(&old).ok();
    }
}

/// Mac: the .app folder. Windows: the .exe file.
fn installed_app() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if cfg!(windows) {
        return Ok(exe);
    }
    let app = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"));
    let app = app.ok_or("This copy runs from the terminal, not as an app.")?;
    if app.components().any(|c| c.as_os_str() == "AppTranslocation") {
        return Err("Move Excalibur to the Applications folder first, then open it again.".into());
    }
    Ok(app.into())
}

/// "Excalibur.app" -> "Excalibur-old.app", in the same folder: a rename there is one step.
fn beside(app: &Path, what: &str) -> PathBuf {
    let part = |p: Option<&std::ffi::OsStr>| p.unwrap_or_default().to_string_lossy().into_owned();
    app.with_file_name(format!("{}-{what}.{}", part(app.file_stem()), part(app.extension())))
}

fn remove(path: &Path) -> std::io::Result<()> {
    if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// Both systems ship curl.
fn download(update: &Update, folder: &Path) -> Result<PathBuf, String> {
    let file = folder.join(FILE);
    let curl = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32\\curl.exe")
    } else {
        "/usr/bin/curl".into()
    };
    let mut command = Command::new(curl);
    command.args(["--fail", "--location", "--proto", "=https", "--silent", "--show-error", "--connect-timeout", "20", "--max-time", "900", "--output"]);
    command.arg(&file).arg(format!("{RELEASES}/v{}/{FILE}", update.version));
    run(command, "The download did not work")?;
    let wanted = if cfg!(windows) { &update.windows } else { &update.mac };
    if !sha256(&file)?.eq_ignore_ascii_case(wanted) {
        return Err("The downloaded file is not the one that was released. Nothing was changed.".into());
    }
    Ok(file)
}

fn sha256(file: &Path) -> Result<String, String> {
    let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
    Ok(Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// The old app ends up beside the new one. A running app can be moved, on both systems.
fn put_in_place(file: &Path, folder: &Path, app: &Path) -> Result<(), String> {
    let old = beside(app, "old");
    let err = |e: std::io::Error| format!("The app file cannot be replaced ({e}).");
    if old.exists() {
        remove(&old).map_err(err)?; // before the swap: after it, nothing may fail
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut unpack = Command::new("/usr/bin/ditto");
        unpack.args(["-x", "-k"]).arg(file).arg(folder);
        run(unpack, "The new app could not be unpacked")?;
        let new = folder.join("Excalibur.app");
        let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string());
        let (from, to) = (path(&new)?, path(app)?);
        // Both change places in one step: there is an app at every moment, also after a power cut.
        // SAFETY: two valid C strings.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
            return Err(err(std::io::Error::last_os_error()));
        }
        std::fs::rename(&new, &old).ok();
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = folder;
        std::fs::rename(app, &old).map_err(err)?;
        std::fs::rename(file, app).map_err(|e| {
            std::fs::rename(&old, app).ok();
            err(e)
        })
    }
}

/// Runs a system tool with no console window.
fn run(mut command: Command, failed: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = command.output().map_err(|e| format!("{failed} ({e})."))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!("{failed} ({}).", String::from_utf8_lossy(&out.stderr).trim()))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// With the real package: the new app takes the place, the old one stays beside it, and a
    /// damaged package changes nothing.
    #[test]
    #[ignore = "needs dist/Excalibur-mac.zip (sh package-mac.sh)"]
    fn swaps_the_app() {
        let zip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/Excalibur-mac.zip");
        let folder = std::env::temp_dir().join(format!("streamer-update-test-{}", std::process::id()));
        let (app, new) = (folder.join("Excalibur.app"), folder.join("new"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(app.join("mark"), "old").unwrap();

        std::fs::write(folder.join("bad.zip"), "no zip").unwrap();
        assert!(put_in_place(&folder.join("bad.zip"), &new, &app).is_err());
        assert!(app.join("mark").exists() && !beside(&app, "old").exists());

        put_in_place(&zip, &new, &app).unwrap();
        assert!(app.join("Contents/MacOS/Excalibur").exists() && !app.join("mark").exists());
        assert!(folder.join("Excalibur-old.app/mark").exists());

        std::fs::write(folder.join("abc"), "abc").unwrap();
        assert_eq!(sha256(&folder.join("abc")).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        std::fs::remove_dir_all(folder).unwrap();
    }
}

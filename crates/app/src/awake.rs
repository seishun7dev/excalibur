// Keeps the screen on while we stream or watch: nobody touches the mouse during a film.

/// The screen stays on until this is dropped. Make and drop it on the UI thread (Windows
/// keeps the request per thread).
pub struct Awake {
    /// macOS's own tool. `-w`: it also ends when this app ends.
    #[cfg(target_os = "macos")]
    tool: Option<std::process::Child>,
}

impl Awake {
    pub fn new() -> Awake {
        #[cfg(windows)]
        win_media::process::keep_awake(true);
        Awake {
            #[cfg(target_os = "macos")]
            tool: std::process::Command::new("/usr/bin/caffeinate")
                .args(["-d", "-i", "-w", &std::process::id().to_string()])
                .spawn()
                .inspect_err(|error| eprintln!("keep awake: {error}"))
                .ok(),
        }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        #[cfg(windows)]
        win_media::process::keep_awake(false);
        #[cfg(target_os = "macos")]
        if let Some(tool) = &mut self.tool {
            tool.kill().ok();
            tool.wait().ok();
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// macOS lists our request while `Awake` lives, and not after.
    #[test]
    fn screen_stays_on_until_dropped() {
        let awake = super::Awake::new();
        let id = awake.tool.as_ref().unwrap().id();
        let listed = || {
            let out = std::process::Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines().any(|l| l.contains(&format!("pid {id}(")) && l.contains("PreventUserIdleDisplaySleep"))
        };
        assert!((0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(40));
            listed()
        }));
        drop(awake);
        assert!(!listed());
    }
}

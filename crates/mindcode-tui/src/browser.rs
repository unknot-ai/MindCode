use std::{env, io, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

const WAIT: Duration = Duration::from_secs(5);

pub(crate) async fn open(url: &str) -> Result<(), String> {
    if ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|name| env::var_os(name).is_some())
    {
        return Err("Open this link in your local browser.\nForward SSH ports 1455 and 1457 for the callback.".into());
    }
    #[cfg(target_os = "macos")]
    let launchers: &[(&Path, &[&str])] = &[(Path::new("open"), &[])];
    #[cfg(not(target_os = "macos"))]
    let launchers: &[(&Path, &[&str])] =
        &[(Path::new("xdg-open"), &[]), (Path::new("gio"), &["open"])];
    open_with(url, launchers, WAIT).await
}

async fn open_with(
    url: &str,
    launchers: &[(&Path, &[&str])],
    wait: Duration,
) -> Result<(), String> {
    let mut available = false;
    for (program, arguments) in launchers {
        let child = Command::new(program)
            .args(*arguments)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => {
                available = true;
                child
            }
            Err(error) => {
                available |= error.kind() != io::ErrorKind::NotFound;
                continue;
            }
        };
        match tokio::time::timeout(wait, child.wait()).await {
            Ok(Ok(status)) if status.success() => return Ok(()),
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => {
                return Err("Could not confirm browser launch. Open the link manually.".into());
            }
            Err(_) => {
                // Some launchers stay alive with the browser. Reap them later;
                // killing them or opening another browser could disrupt sign-in.
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                return Err("Browser launch did not finish. Open the link manually.".into());
            }
        }
    }
    Err(if available {
        "Could not open a browser. Open the link manually."
    } else {
        "No browser launcher is available. Open the link manually."
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = env::temp_dir().join(format!(
                "mindcode-browser-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn program(&self, name: &str, body: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn browser_launch_depends_on_the_session_before_the_operating_system() {
        const MODE: &str = "MINDCODE_TEST_BROWSER_MODE";
        const MARKER: &str = "MINDCODE_TEST_BROWSER_MARKER";
        const URL: &str = "https://auth.example.test/authorize?state=fixture&code_challenge=a";
        // Run the production entry point in a separate process so environment
        // changes cannot affect other tests or open a real browser.
        if let Ok(mode) = env::var(MODE) {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(open(URL));
            if mode == "ssh" {
                assert!(result.unwrap_err().contains("your local browser"));
            } else {
                assert_eq!(mode, "local");
                result.unwrap();
            }
            return;
        }

        let fixture = Fixture::new();
        for program in ["open", "xdg-open", "gio"] {
            fixture.program(
                program,
                "printf '%s\\n' \"$0\" \"$@\" > \"$MINDCODE_TEST_BROWSER_MARKER\"",
            );
        }
        let marker = fixture.0.join("launched");
        let ssh_variables = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"];
        for remote in [
            Some("SSH_CONNECTION"),
            Some("SSH_TTY"),
            Some("SSH_CLIENT"),
            None,
        ] {
            let mut child = std::process::Command::new(env::current_exe().unwrap());
            child
                .args(["--exact", "browser::tests::browser_launch_depends_on_the_session_before_the_operating_system"])
                .env(MODE, if remote.is_some() { "ssh" } else { "local" })
                .env(MARKER, &marker)
                .env("PATH", &fixture.0)
                .env("DISPLAY", ":fixture")
                .env("WAYLAND_DISPLAY", "fixture")
                .stdin(Stdio::null());
            for variable in ssh_variables {
                child.env_remove(variable);
            }
            if let Some(variable) = remote {
                child.env(variable, "fixture");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{remote:?}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if remote.is_some() {
                assert!(
                    !marker.exists(),
                    "SSH launched a browser through {remote:?}"
                );
            } else {
                let program = if cfg!(target_os = "macos") {
                    "open"
                } else {
                    "xdg-open"
                };
                assert_eq!(
                    fs::read_to_string(&marker).unwrap(),
                    format!("{}\n{URL}\n", fixture.0.join(program).display())
                );
            }
        }
    }

    #[tokio::test]
    async fn falls_back_after_missing_and_failed_launchers_without_a_shell() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing");
        let failed = fixture.program("failed", "exit 7");
        let accepted = fixture.program("accepted", "printf '%s\\n' \"$1\" \"$3\" > \"$2\"");
        let unused = fixture.program("unused", "touch \"$1\"");
        let captured = fixture.0.join("arguments");
        let marker = fixture.0.join("unused-marker");
        let url = "https://auth.example.test/authorize?state=fixture&code_challenge=a;$(bad)";
        open_with(
            url,
            &[
                (&missing, &[]),
                (&failed, &[]),
                (&accepted, &["open", captured.to_str().unwrap()]),
                (&unused, &[marker.to_str().unwrap()]),
            ],
            WAIT,
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(captured).unwrap(),
            format!("open\n{url}\n")
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn missing_launchers_are_reported_without_including_the_url() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing");
        let error = open_with(
            "https://auth.example.test/private",
            &[(&missing, &[])],
            WAIT,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "No browser launcher is available. Open the link manually."
        );
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported_without_launcher_output() {
        let fixture = Fixture::new();
        let failed = fixture.program("failed", "printf '%s\\n' \"$1\" >&2\nexit 4");
        let error = open_with("https://auth.example.test/private", &[(&failed, &[])], WAIT)
            .await
            .unwrap_err();
        assert_eq!(error, "Could not open a browser. Open the link manually.");
    }

    #[tokio::test]
    async fn timeout_keeps_the_launcher_alive_without_opening_a_second_browser() {
        let fixture = Fixture::new();
        let waiting = fixture.program(
            "waiting",
            "while [ ! -e \"$1\" ]; do sleep 0.01; done\nprintf finished > \"$2\"",
        );
        let unused = fixture.program("unused", "touch \"$1\"");
        let release = fixture.0.join("release");
        let finished = fixture.0.join("finished");
        let marker = fixture.0.join("unused-marker");
        let result = open_with(
            "https://auth.example.test/private",
            &[
                (
                    &waiting,
                    &[release.to_str().unwrap(), finished.to_str().unwrap()],
                ),
                (&unused, &[marker.to_str().unwrap()]),
            ],
            Duration::from_millis(20),
        )
        .await;
        fs::write(release, "continue").unwrap();
        let error = result.unwrap_err();
        assert_eq!(
            error,
            "Browser launch did not finish. Open the link manually."
        );
        assert!(!marker.exists());
        tokio::time::timeout(WAIT, async {
            while fs::read_to_string(&finished).ok().as_deref() != Some("finished") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the timed-out launcher was killed");
        assert_eq!(fs::read_to_string(finished).unwrap(), "finished");
    }
}

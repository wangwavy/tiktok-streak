//! Runs the real program in a folder of its own. Nothing here opens TikTok: the "browser" is a
//! dummy script, and on Linux so is `crontab`.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Child;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str, config: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ts_cli_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("config.toml"), config).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.path(file)).unwrap_or_default()
    }

    #[cfg(unix)]
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(windows)]
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path("bin").join(format!("{name}.cmd"));
        fs::write(&path, format!("@echo off\r\n{body}\r\n")).unwrap();
        path
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tiktok-streak"));
        cmd.arg("--dir")
            .arg(&self.0)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // On Linux, only the fake programs are in PATH, so the real schedule of this computer is left alone
        #[cfg(target_os = "linux")]
        cmd.env("PATH", self.path("bin"))
            .env("HOME", &self.0)
            .env_remove("XDG_CONFIG_HOME");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_for(mut what: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if what() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(target_os = "linux")]
fn is_running(pid: &str) -> bool {
    let stat = fs::read_to_string(Path::new("/proc").join(pid).join("stat"));
    stat.is_ok_and(|s| !s.contains(") Z "))
}

#[cfg(target_os = "linux")]
fn signal(child: &Child, name: &str) {
    let sent = Command::new("kill")
        .arg(name)
        .arg(child.id().to_string())
        .status();
    assert!(sent.unwrap().success());
}

const ANNA: &str = "[[targets]]\nlabel = \"Anna (@anna)\"\nuser_id = \"5\"\n";

#[test]
fn message_for_an_unknown_handle_does_not_go_to_a_similar_one() {
    let dir = Folder::new("handle", ANNA);
    let out = dir.run(&["set-message", "@ann", "miss you"]);
    assert!(!out.status.success());
    assert!(!dir.read("config.toml").contains("miss you"));
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_a_command_closes_its_browser() {
    for name in ["-TERM", "-HUP", "-INT", "-KILL"] {
        let dir = Folder::new(&format!("stop{name}"), ANNA);
        let browser = dir.script(
            "browser",
            &format!(
                "echo $$ > '{}'\nexec /bin/sleep 60",
                dir.path("pid").display()
            ),
        );
        let mut child = dir
            .command(&["list"])
            .env("CHROME_BIN", &browser)
            .spawn()
            .unwrap();
        assert!(wait_for(|| dir.read("pid").ends_with('\n')));
        let pid = dir.read("pid").trim().to_string();
        signal(&child, name);
        child.wait().unwrap();
        let closed = wait_for(|| !is_running(&pid));
        if !closed {
            let _ = Command::new("kill").arg(&pid).status();
        }
        assert!(closed, "browser still running after {name}");
    }
}

#[test]
fn scheduled_run_waits_while_another_command_is_open() {
    let dir = Folder::new("lock", ANNA);
    let lock = fs::File::create(dir.path(".run.lock")).unwrap();
    lock.lock().unwrap();
    // A run by hand just says so
    assert!(dir.run(&["run", "--no-schedule-sync"]).status.success());

    let log = dir.path("log");
    let args = [
        "run",
        "--retry",
        "--no-schedule-sync",
        "--log-file",
        log.to_str().unwrap(),
    ];
    let browser = broken_browser(&dir);
    let mut child = dir
        .command(&args)
        .env("CHROME_BIN", browser)
        .spawn()
        .unwrap();
    assert!(wait_for(
        || dir.read("log").contains("Waiting for another") || child.try_wait().unwrap().is_some()
    ));
    let gave_up = child.try_wait().unwrap();
    assert!(gave_up.is_none(), "skipped the day: {gave_up:?}");
    // It goes on as soon as the other command is done
    drop(lock);
    let went_on = wait_for(|| dir.read("log").contains("Run failed: Browser exited"));
    let _ = child.kill();
    let _ = child.wait();
    assert!(went_on);
}

/// A `crontab` for `dir` that keeps its table in the file `tab`.
#[cfg(target_os = "linux")]
fn fake_crontab(dir: &Folder, tab: &Path) {
    dir.script(
        "crontab",
        &format!(
            "if [ \"$1\" = -l ]; then [ -f '{0}' ] && exec /bin/cat '{0}'; echo 'no crontab' >&2; exit 1; fi\n\
             exec /bin/cat > '{0}'",
            tab.display()
        ),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn schedule_is_installed_again_when_the_computer_lost_it() {
    let dir = Folder::new("resync", ANNA);
    let tab = dir.path("tab");
    fake_crontab(&dir, &tab);
    let set = ["config", "set", "schedule.time", "06:30"];
    assert!(dir.run(&set).status.success());
    assert!(dir.read("tab").contains("30 6-23 * * *"));
    // The folder moved to a new computer, or the task was deleted by hand
    fs::remove_file(&tab).unwrap();
    assert!(dir.run(&set).status.success());
    assert!(dir.read("tab").contains("30 6-23 * * *"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_second_folder_leaves_the_task_of_the_first_alone() {
    let first = Folder::new("first", ANNA);
    let second = Folder::new("second", ANNA);
    for dir in [&first, &second] {
        fake_crontab(dir, &first.path("tab"));
    }
    assert!(first.run(&["schedule", "install"]).status.success());
    let installed = first.read("tab");
    assert!(installed.contains(first.0.to_str().unwrap()));
    for args in [
        &["config", "set", "schedule.time", "07:00"][..],
        &["schedule", "install"],
        &["schedule", "remove"],
        &["config", "set", "schedule.enabled", "false"],
    ] {
        let out = second.run(args);
        assert_eq!(out.status.success(), args[0] == "config", "{args:?}");
        assert_eq!(first.read("tab"), installed, "{args:?}");
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        let told = said.contains(first.0.to_str().unwrap());
        assert_eq!(told, !args.contains(&"false"), "{args:?}: {said}");
    }
    // With a name of its own it gets its own task, and `--force` takes one over
    for (key, value) in [
        ("schedule.enabled", "true"),
        ("schedule.task_name", "Second"),
    ] {
        second.run(&["config", "set", key, value]);
    }
    assert!(first.read("tab").starts_with(&installed));
    assert!(first.read("tab").contains(second.0.to_str().unwrap()));
    second.run(&["config", "set", "schedule.task_name", "TikTokStreak"]);
    let force = ["schedule", "install", "--force"];
    assert!(second.run(&force).status.success());
    assert!(
        !first
            .read("tab")
            .contains(first.0.join("last").to_str().unwrap())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_task_that_may_be_of_another_folder_is_left_alone() {
    let first = Folder::new("unsure_first", ANNA);
    let second = Folder::new("unsure_second", ANNA);
    let tab = first.path("tab");
    fake_crontab(&second, &tab);
    fake_crontab(&first, &tab);
    assert!(first.run(&["schedule", "install"]).status.success());
    let installed = first.read("tab");
    let edited = installed.replace(" run --retry", " -v run --retry");
    let attempts = [
        &["config", "set", "schedule.enabled", "false"][..],
        &["config", "set", "schedule.enabled", "true"],
        &["schedule", "install"],
        &["schedule", "remove"],
    ];
    // Its line was changed by hand, or its folder is on a drive that is not connected
    let away = first.0.with_extension("away");
    for (table, folder_is_away) in [(&edited, false), (&installed, true)] {
        fs::write(&tab, table).unwrap();
        for args in attempts {
            if folder_is_away {
                fs::rename(&first.0, &away).unwrap();
                fake_crontab(&second, &away.join("tab"));
            }
            second.run(args);
            if folder_is_away {
                fs::rename(&away, &first.0).unwrap();
            }
            assert_eq!(&first.read("tab"), table, "{args:?} {folder_is_away}");
        }
        fake_crontab(&second, &tab);
    }
    let force = ["schedule", "remove", "--force"];
    assert!(second.run(&force).status.success());
    assert!(!first.read("tab").contains("# BEGIN"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_task_that_cannot_be_read_is_not_called_removed() {
    let dir = Folder::new("unreadable", ANNA);
    dir.script("crontab", "echo 'cannot open your crontab' >&2; exit 1");
    for force in [
        &["schedule", "remove"][..],
        &["schedule", "remove", "--force"],
    ] {
        let out = dir.run(force);
        assert!(!out.status.success(), "{force:?}");
        assert!(out.stdout.is_empty(), "{force:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn another_copy_of_the_program_does_not_take_the_task_over() {
    let dir = Folder::new("copy", ANNA);
    fake_crontab(&dir, &dir.path("tab"));
    assert!(dir.run(&["schedule", "install"]).status.success());
    let installed = dir.read("tab");
    let copy = dir.path("copy");
    fs::copy(env!("CARGO_BIN_EXE_tiktok-streak"), &copy).unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&copy);
        cmd.arg("--dir").arg(&dir.0).args(args);
        cmd.env("PATH", dir.path("bin")).env("HOME", &dir.0);
        cmd.output().unwrap()
    };
    run(&["config", "set", "behavior.run_timeout_secs", "180"]);
    assert_eq!(dir.read("tab"), installed);
    assert!(run(&["schedule", "install"]).status.success());
    assert!(dir.read("tab").contains(copy.to_str().unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn switching_the_schedule_off_by_hand_stops_the_next_scheduled_run() {
    let dir = Folder::new("off_by_hand", ANNA);
    fake_crontab(&dir, &dir.path("tab"));
    let browser = broken_browser(&dir);
    assert!(dir.run(&["schedule", "install"]).status.success());
    fs::write(
        dir.path("config.toml"),
        format!("[schedule]\nenabled = false\ntime = \"00:00\"\n{ANNA}"),
    )
    .unwrap();
    let run = || {
        let mut cmd = dir.command(&["run", "--retry"]);
        cmd.env("CHROME_BIN", &browser).output().unwrap()
    };
    assert!(run().status.success());
    assert!(!dir.read("tab").contains("# BEGIN"));
    assert_eq!(dir.read("starts"), "");
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_at_sign_in_does_not_send_before_the_set_time() {
    let browser = |dir: &Folder| broken_browser(dir);
    // `TZ` makes it 22:00 and 02:00 or so, whatever the time is now
    let hour: i32 = {
        let out = Command::new("date").args(["-u", "+%H"]).output().unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    let zone = |wanted: i32| {
        // POSIX zones have the sign the other way round
        let behind = (hour - wanted).rem_euclid(24);
        format!("XXX{}", if behind > 12 { behind - 24 } else { behind })
    };
    let config = format!("[schedule]\ntime = \"12:00\"\nretry_count = 0\n{ANNA}");
    for (now, starts) in [(8, ""), (16, "x\n")] {
        let dir = Folder::new(&format!("early_{now}"), &config);
        let out = dir
            .command(&["run", "--retry", "--no-schedule-sync"])
            .env("CHROME_BIN", browser(&dir))
            .env("TZ", zone(now))
            .output()
            .unwrap();
        assert_eq!(out.status.success(), starts.is_empty(), "at {now}");
        assert_eq!(dir.read("starts"), starts, "at {now}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nothing_is_scheduled_without_targets() {
    let dir = Folder::new("no_targets", "message = \"hi\"\n");
    fake_crontab(&dir, &dir.path("tab"));
    dir.run(&["config", "set", "schedule.time", "07:00"]);
    assert_eq!(dir.read("tab"), "");
    fs::remove_file(dir.path("config.toml")).unwrap();
    assert!(!dir.run(&["schedule", "install"]).status.success());
    assert_eq!(dir.read("tab"), "");
}

#[cfg(target_os = "linux")]
#[test]
fn a_task_name_in_other_letter_case_keeps_the_task() {
    let dir = Folder::new("case", ANNA);
    fake_crontab(&dir, &dir.path("tab"));
    assert!(dir.run(&["schedule", "install"]).status.success());
    let rename = ["config", "set", "schedule.task_name", "tiktokstreak"];
    assert!(dir.run(&rename).status.success());
    assert_eq!(dir.read("tab").matches("# BEGIN").count(), 1);
    assert!(dir.read("tab").contains("BEGIN tiktok-streak:tiktokstreak"));

    let dir = Folder::new("case_systemd", ANNA);
    dir.script("systemctl", "exit 0");
    assert!(dir.run(&["schedule", "install"]).status.success());
    assert!(dir.run(&rename).status.success());
    let timer = ".config/systemd/user/tiktok-streak-tiktokstreak.timer";
    assert!(dir.path(timer).exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_for_one_friend_leaves_the_schedule_alone() {
    let dir = Folder::new("only", ANNA);
    fake_crontab(&dir, &dir.path("tab"));
    let browser = dir.script("browser", "exit 1");
    for args in [
        &["run", "--only", "anna"][..],
        &["run", "--message", "hi"],
        &["run", "--force"],
    ] {
        let _ = dir.command(args).env("CHROME_BIN", &browser).output();
        assert_eq!(dir.read("tab"), "", "{args:?}");
    }
    let _ = dir.command(&["run"]).env("CHROME_BIN", &browser).output();
    assert!(dir.read("tab").contains("# BEGIN"));
}

#[cfg(target_os = "linux")]
#[test]
fn an_edit_with_a_typo_is_kept() {
    let dir = Folder::new("edit", ANNA);
    let editor = dir.script("editor", "echo 'mesage = \"long new text\"' > \"$1\"");
    let out = dir
        .command(&["config", "edit"])
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(dir.read("config.toml"), ANNA);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let kept = fs::read_dir(&dir.0).unwrap().flatten().any(|f| {
        err.contains(f.file_name().to_str().unwrap())
            && fs::read_to_string(f.path()).is_ok_and(|t| t.contains("long new text"))
    });
    assert!(kept, "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn an_editor_that_returns_at_once_still_gets_its_edit_saved() {
    use std::io::Write;
    let dir = Folder::new("edit_later", ANNA);
    let editor = dir.script(
        "editor",
        &format!("echo \"$1\" > '{}'", dir.path("opened").display()),
    );
    let mut child = dir
        .command(&["config", "edit"])
        .env("VISUAL", &editor)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(|| dir.read("opened").ends_with('\n')));
    let copy = dir.read("opened").trim().to_string();
    std::thread::sleep(Duration::from_millis(300));
    fs::write(&copy, format!("message = \"new\"\n{ANNA}")).expect("the copy is gone");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(dir.read("config.toml").contains("message = \"new\""));
    assert!(!Path::new(&copy).exists());
}

/// A browser that notes each start and then fails.
fn broken_browser(dir: &Folder) -> PathBuf {
    let starts = dir.path("starts");
    #[cfg(unix)]
    {
        dir.script(
            "browser",
            &format!("echo x >> '{}'\nexit 1", starts.display()),
        )
    }
    #[cfg(windows)]
    {
        dir.script(
            "browser",
            &format!("echo x>> \"{}\"\r\nexit /b 1", starts.display()),
        )
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nobody_gets_a_second_message_on_the_same_day() {
    let dir = Folder::new("sent", ANNA);
    let browser = broken_browser(&dir);
    let today = Command::new("date").arg("+%F").output().unwrap().stdout;
    let today = String::from_utf8(today).unwrap();
    let record = |date: &str| {
        format!(
            "{{\"sent\":{{\"uid:5\":{{\"label\":\"Anna\",\"date\":\"{date}\",\"time\":\"00:01:00\",\"message\":\"hi\"}}}}}}"
        )
    };
    let run = |args: &[&str]| {
        dir.command(args)
            .env("CHROME_BIN", &browser)
            .output()
            .unwrap()
    };
    let tomorrow = Command::new("date")
        .args(["-d", "tomorrow", "+%F"])
        .output();
    let tomorrow = String::from_utf8(tomorrow.unwrap().stdout).unwrap();
    for date in [today.trim(), tomorrow.trim()] {
        fs::write(dir.path("state.json"), record(date)).unwrap();
        for args in [
            &["run"][..],
            &["run", "--retry"],
            &["run", "--only", "anna"],
        ] {
            assert!(run(args).status.success(), "{args:?} {date}");
            assert_eq!(dir.read("starts"), "", "{args:?} {date}");
        }
    }
    // The file is in a synced folder that is not there yet
    fs::remove_file(dir.path("state.json")).unwrap();
    std::os::unix::fs::symlink("/not/here", dir.path("state.json")).unwrap();
    assert!(!run(&["run"]).status.success());
    assert_eq!(dir.read("starts"), "");
    fs::remove_file(dir.path("state.json")).unwrap();
    fs::write(dir.path("state.json"), record("2000-01-01")).unwrap();
    assert!(!run(&["run"]).status.success());
    assert_eq!(dir.read("starts"), "x\n");
}

#[test]
fn only_takes_the_exact_friend_and_never_guesses() {
    let joanna = ANNA
        .replace("Anna (@anna)", "Joanna (@joanna)")
        .replace('5', "6");
    let jo = ANNA.replace("Anna (@anna)", "Jo").replace('5', "7");
    let dir = Folder::new("only_exact", &format!("{ANNA}{joanna}{jo}"));
    let browser = broken_browser(&dir);
    for (only, starts) in [
        ("anna", 1),
        ("ann", 1),
        ("nobody", 1),
        ("joanna", 2),
        ("jo", 3),
    ] {
        let args = ["run", "--no-schedule-sync", "--only", only];
        let out = dir.command(&args).env("CHROME_BIN", &browser).output();
        assert!(!out.unwrap().status.success());
        assert_eq!(dir.read("starts").lines().count(), starts, "{only}");
    }
    dir.run(&["disable", "jo"]);
    assert!(
        dir.run(&["run", "--no-schedule-sync", "--only", "jo"])
            .status
            .success()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn what_a_browser_that_failed_leaves_running_is_ended() {
    let dir = Folder::new("helper", ANNA);
    let pid_file = dir.path("pid");
    let browser = dir.script(
        "browser",
        &format!(
            "/bin/sleep 60 &\necho $! > '{}'\nexit 1",
            pid_file.display()
        ),
    );
    let out = dir.command(&["list"]).env("CHROME_BIN", &browser).output();
    assert!(!out.unwrap().status.success());
    let pid = dir.read("pid").trim().to_string();
    let ended = wait_for(|| !is_running(&pid));
    if !ended {
        let _ = Command::new("kill").arg(&pid).status();
    }
    assert!(ended);
}

#[test]
fn a_browser_setting_that_points_nowhere_is_an_error() {
    let dir = Folder::new("no_browser", ANNA);
    let out = dir
        .command(&["list"])
        .env("CHROME_BIN", "/not/here")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("CHROME_BIN is set to /not/here"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_relogin_that_is_given_up_keeps_the_old_sign_in() {
    let dir = Folder::new("relogin", ANNA);
    let browser = broken_browser(&dir);
    fs::create_dir(dir.path(".profile")).unwrap();
    fs::write(dir.path(".profile/cookies"), "session").unwrap();
    let out = dir
        .command(&["relogin"])
        .env("CHROME_BIN", &browser)
        .output();
    assert!(!out.unwrap().status.success());
    assert_eq!(dir.read("starts"), "x\n");
    assert_eq!(dir.read(".profile/cookies"), "session");
    assert!(!dir.path(".profile.old").exists());

    // Killed before it got to a new one, it is put back first
    let _ = dir
        .command(&["relogin"])
        .env("CHROME_BIN", dir.script("slow", "exec /bin/sleep 60"))
        .spawn()
        .map(|mut child| {
            assert!(wait_for(
                || dir.path(".profile.old").exists() && dir.path(".profile").exists()
            ));
            child.kill().unwrap();
            child.wait().unwrap();
        });
    assert_eq!(dir.read(".profile.old/cookies"), "session");
    for args in [&["relogin"][..], &["run", "--no-schedule-sync"]] {
        let out = dir.command(args).env("CHROME_BIN", &browser).output();
        assert!(!out.unwrap().status.success());
        assert_eq!(dir.read(".profile/cookies"), "session", "{args:?}");
    }
}

#[test]
fn the_launcher_passes_on_arguments_and_the_result() {
    let dir = Folder::new("launcher", ANNA);
    let launch = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tiktok-streakw"));
        cmd.arg("--dir").arg(&dir.0).args(["config", "validate"]);
        cmd.status().unwrap().code()
    };
    assert_eq!(launch(), Some(0));
    fs::write(dir.path("config.toml"), "mesage = \"typo\"").unwrap();
    assert_eq!(launch(), Some(1));
}

/// Runs the program until it sends an alert that contains `text`, and returns what it sent.
fn alert_of(dir: &Folder, port: std::net::TcpListener, args: &[&str], text: &str) -> String {
    use std::io::{Read, Write};
    port.set_nonblocking(true).unwrap();
    let mut child = dir.command(args).env("NO_PROXY", "*").spawn().unwrap();
    let mut alert = String::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) && alert.is_empty() {
        if let Ok((mut sock, _)) = port.accept() {
            sock.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 4096];
            while !alert.contains(text) {
                match sock.read(&mut buf) {
                    Ok(n) if n > 0 => alert.push_str(&String::from_utf8_lossy(&buf[..n])),
                    _ => break,
                }
            }
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        } else if child.try_wait().unwrap().is_some() {
            break;
        } else {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    if args[0] == "daemon" {
        // It goes on when the config is fixed
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    } else {
        assert!(!child.wait().unwrap().success());
    }
    alert
}

#[test]
fn a_day_that_cannot_start_sends_an_alert() {
    for (name, schedule, args, text) in [
        (
            "config",
            "time = \"25:00\"",
            &["run", "--retry", "--no-schedule-sync"][..],
            "25:00",
        ),
        ("daemon", "time = \"25:00\"", &["daemon"], "25:00"),
        (
            "lock",
            "",
            &["run", "--retry", "--no-schedule-sync"],
            "lockfile",
        ),
        (
            "typo",
            "tme = \"01:00\"",
            &["run", "--retry", "--no-schedule-sync"],
            "tme",
        ),
        (
            "syntax",
            "time = 01:00",
            &["run", "--retry", "--no-schedule-sync"],
            "line 2",
        ),
        (
            "nobody",
            "",
            &["run", "--retry", "--no-schedule-sync"],
            "no targets",
        ),
    ] {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", port.local_addr().unwrap());
        let config = format!(
            "[schedule]\n{schedule}\n[notifications]\nwebhook_url = \"{url}\"\n{}",
            if name == "nobody" { "" } else { ANNA }
        );
        let dir = Folder::new(&format!("alert_{name}"), &config);
        if name == "lock" {
            // For example a folder on a full or read-only disk
            fs::create_dir(dir.path(".run.lock")).unwrap();
        }
        let alert = alert_of(&dir, port, args, text);
        assert!(alert.contains(text), "no alert for {name}: {alert:?}");
    }
}

#[test]
fn a_day_of_failed_scheduled_runs_sends_one_alert() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", port.local_addr().unwrap());
    let config = format!(
        "[schedule]\ntime = \"00:00\"\nretry_count = 0\n[notifications]\nwebhook_url = \"{url}\"\n{ANNA}"
    );
    let dir = Folder::new("one_alert", &config);
    let browser = broken_browser(&dir);
    #[cfg(target_os = "linux")]
    dir.script("crontab", "exit 0");
    let run = |args: &[&str]| {
        let mut cmd = dir.command(args);
        cmd.env("CHROME_BIN", &browser).env("NO_PROXY", "*");
        assert!(!cmd.output().unwrap().status.success(), "{args:?}");
    };
    let alerts = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut count = 0;
        loop {
            let (mut sock, _) = port.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap();
            if buf[..n].starts_with(b"stop") {
                return count;
            }
            count += 1;
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let scheduled = ["run", "--retry", "--no-schedule-sync"];
    for _ in 0..3 {
        run(&scheduled);
    }
    assert_eq!(dir.read("starts").lines().count(), 3);
    // By hand every failure is sent
    run(&["run", "--no-schedule-sync"]);
    use std::io::Write;
    let address = url.trim_start_matches("http://").trim_end_matches("/hook");
    let mut stop = std::net::TcpStream::connect(address).unwrap();
    stop.write_all(b"stop").unwrap();
    assert_eq!(alerts.join().unwrap(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn an_edit_is_kept_whatever_goes_wrong_after_it() {
    let dir = Folder::new("edit_lost", ANNA);
    let edit = "echo 'message = \"long new text\"' > \"$1\"";
    let kept = || {
        fs::read_dir(&dir.0).unwrap().flatten().any(|f| {
            let is_copy = f.file_name().to_string_lossy().starts_with("config.tmp");
            is_copy && fs::read_to_string(f.path()).is_ok_and(|t| t.contains("long new text"))
        })
    };
    let run = |editor: &Path| {
        let mut cmd = dir.command(&["config", "edit"]);
        cmd.env("VISUAL", editor).output().unwrap()
    };
    assert!(
        !run(&dir.script("fails", &format!("{edit}\nexit 1")))
            .status
            .success()
    );
    assert!(kept());
    // Another command is open when the editor closes
    for f in fs::read_dir(&dir.0).unwrap().flatten() {
        if f.file_name().to_string_lossy().starts_with("config.tmp") {
            fs::remove_file(f.path()).unwrap();
        }
    }
    let lock = fs::File::create(dir.path(".run.lock")).unwrap();
    lock.lock().unwrap();
    assert!(!run(&dir.script("works", edit)).status.success());
    assert!(kept());
    assert_eq!(dir.read("config.toml"), ANNA);
}

#[test]
fn a_new_starter_config_has_every_setting_and_takes_a_target_by_hand() {
    let dir = Folder::new("init", "message = \"old\"\n");
    assert!(!dir.run(&["config", "init"]).status.success());
    assert!(dir.run(&["config", "init", "--force"]).status.success());
    let config = dir.read("config.toml");
    assert!(config.contains("settle_ms") && !config.contains("old"));
    fs::write(dir.path("config.toml"), format!("{config}\n{ANNA}")).unwrap();
    assert!(dir.run(&["config", "validate"]).status.success());
}

#[cfg(target_os = "linux")]
#[test]
fn an_edit_never_replaces_what_another_command_saved_meanwhile() {
    let dir = Folder::new("edit_race", ANNA);
    let config = dir.path("config.toml");
    let editor = dir.script(
        "editor",
        &format!(
            "echo 'message = \"mine\"' > \"$1\"\necho 'message = \"theirs\"' > '{}'",
            config.display()
        ),
    );
    let mut cmd = dir.command(&["config", "edit"]);
    let out = cmd.env("VISUAL", editor).output().unwrap();
    assert!(!out.status.success());
    assert!(dir.read("config.toml").contains("theirs"));
}

#[test]
fn the_alert_address_is_neither_shown_nor_readable_by_others() {
    let dir = Folder::new("secret", ANNA);
    // Nobody listens there
    let url = "http://127.0.0.1:9/SECRET";
    for args in [
        &["config", "set", "notifications.webhook_url", url][..],
        &["config", "show"],
    ] {
        let out = dir.run(args);
        let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(out.status.success() && !said.contains("SECRET"), "{said}");
        assert!(said.contains("http://127.0.0.1/***"), "{said}");
    }
    let log = dir.path("log");
    let browser = broken_browser(&dir);
    let args = ["run", "--no-schedule-sync", "--log-file"];
    let mut cmd = dir.command(&args);
    dir.run(&["config", "set", "notifications.notify_on_failure", "false"]);
    cmd.arg(&log).env("CHROME_BIN", browser).output().unwrap();
    let said = dir.read("log");
    assert!(
        said.contains("Run failed") && !said.contains("[webhook]"),
        "{said}"
    );
    #[cfg(unix)]
    for (file, mode) in [
        ("config.toml", 0o600),
        ("state.json", 0o600),
        ("log", 0o600),
        (".profile", 0o700),
    ] {
        let now = fs::metadata(dir.path(file)).unwrap().permissions().mode();
        assert_eq!(now & 0o777, mode, "{file}");
    }
}

#[test]
fn config_edit_abort_on_eof_does_not_create_config() {
    let dir = Folder::new("edit_eof_new", ANNA);
    fs::remove_file(dir.path("config.toml")).unwrap();
    #[cfg(unix)]
    let editor = dir.script("noop_ed", "exit 0");
    #[cfg(windows)]
    let editor = dir.script("noop_ed", "exit /b 0");
    let out = dir
        .command(&["config", "edit"])
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "EOF abort must fail, not save new config"
    );
    assert!(
        !dir.path("config.toml").exists(),
        "config.toml must not be created"
    );
}

#[test]
fn a_message_can_start_with_a_dash() {
    let dir = Folder::new("dash", ANNA);
    let set = ["config", "set", "message", "-_-"];
    assert!(dir.run(&set).status.success());
    assert!(dir.read("config.toml").starts_with("message = \"-_-\""));
    fs::write(dir.path("config.toml"), ANNA).unwrap();
    assert!(dir.run(&["set-message", "@anna", "-_-"]).status.success());
    assert!(dir.read("config.toml").contains("message = \"-_-\""));
    assert!(
        dir.run(&["set-message", "@anna", "--clear"])
            .status
            .success()
    );
    assert!(!dir.read("config.toml").contains("message"));
}

#[test]
fn a_sign_in_after_a_killed_relogin_is_not_replaced_by_the_old_one() {
    let dir = Folder::new("login_after", ANNA);
    let browser = broken_browser(&dir);
    for (profile, text) in [(".profile", "half"), (".profile.old", "old")] {
        fs::create_dir(dir.path(profile)).unwrap();
        fs::write(dir.path(profile).join("cookies"), text).unwrap();
    }
    let _ = dir.command(&["login"]).env("CHROME_BIN", browser).output();
    assert_eq!(dir.read(".profile/cookies"), "old");
    assert!(!dir.path(".profile.old").exists());
}

#[test]
fn a_schedule_that_is_off_sends_nothing_even_if_its_task_is_still_there() {
    let config = format!("[schedule]\nenabled = false\ntime = \"00:00\"\n{ANNA}");
    let dir = Folder::new("off_no_state", &config);
    let browser = broken_browser(&dir);
    let args = ["run", "--retry", "--no-schedule-sync"];
    let out = dir.command(&args).env("CHROME_BIN", browser).output();
    assert!(out.unwrap().status.success());
    assert_eq!(dir.read("starts"), "");
}

#[test]
fn a_scheduled_run_goes_on_without_its_terminal() {
    let dir = Folder::new(
        "no_terminal",
        &format!("[schedule]\ntime = \"00:00\"\nretry_count = 0\n{ANNA}"),
    );
    let browser = broken_browser(&dir);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = dir
        .command(&["run", "--retry", "--no-schedule-sync"])
        .env("CHROME_BIN", browser)
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .output();
    assert_eq!(out.unwrap().status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn scheduling_does_not_need_a_terminal_either() {
    let dir = Folder::new("no_terminal_sync", ANNA);
    let tab = dir.path("tab");
    fake_crontab(&dir, &tab);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    // With CHROME_BIN set there is a hint to print right after the task is installed
    let out = dir
        .command(&["run"])
        .env("CHROME_BIN", broken_browser(&dir))
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .output();
    assert!(dir.read("tab").contains("BEGIN tiktok-streak"));
    assert_eq!(out.unwrap().status.code(), Some(1));
}

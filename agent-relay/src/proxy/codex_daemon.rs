//! Áp dụng tài khoản Codex vừa chuyển cho các tiến trình Codex đang chạy.
//!
//! Codex chỉ đọc `auth.json` lúc khởi động rồi giữ trong bộ nhớ, nên đổi tệp này không có tác dụng
//! với tiến trình đang chạy. Phiên terminal đi qua daemon sẽ nhận tài khoản mới sau khi daemon
//! khởi động lại. Các tiến trình tự giữ đăng nhập (VS Code, Codex desktop, `codex exec`) thì không,
//! nên chỉ liệt kê để người dùng tự mở lại.

use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{process::Command, sync::Mutex};

/// Thời gian chờ lượt đang chạy kết thúc trước khi ép daemon dừng. Nếu không ép, Codex chờ tới
/// 60 giây và trong lúc đó mọi phiên trên daemon vẫn kẹt ở tài khoản cũ.
const SWITCH_GRACE: Duration = Duration::from_secs(5);
/// Thời gian tối đa để daemon dừng hẳn và chạy lại sau khi đã ép.
const FORCED_LIMIT: Duration = Duration::from_secs(40);
/// `shutdownGraceSeconds` của Codex tối đa là 5 phút, cộng thêm thời gian khởi động.
const GRACEFUL_LIMIT: Duration = Duration::from_secs(6 * 60);

/// Kết quả áp dụng tài khoản, gửi về cho CLI, TUI và giao diện web hiển thị.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct SwitchReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    NotRunning,
    /// Daemon đã khởi động sau lần đổi đăng nhập gần nhất nên đang dùng đúng tài khoản.
    UpToDate,
    Restarted,
    Forced,
    Failed(String),
}

/// Một lần chuyển tài khoản cần áp dụng cho các tiến trình Codex.
pub struct LoginChange {
    pub codex_dir: PathBuf,
    /// Thời điểm `auth.json` được đổi sang tài khoản hiện tại; `None` nếu không rõ.
    pub written_at: Option<SystemTime>,
    /// `false` khi người dùng chọn lại đúng tài khoản đang dùng.
    pub switched: bool,
    /// `true` khi người dùng chủ động chuyển: được phép ngắt lượt đang chạy sau `SWITCH_GRACE`.
    pub interrupt_turns: bool,
}

/// Thời điểm đổi đăng nhập gần nhất mà daemon chắc chắn đã áp dụng. Khóa này cũng đảm bảo các lần
/// chuyển liên tiếp không khởi động lại daemon chồng lên nhau.
pub type AppliedLogin = Arc<Mutex<Option<SystemTime>>>;

impl LoginChange {
    /// Chạy trong task riêng để việc khởi động lại vẫn hoàn tất khi client ngắt kết nối giữa chừng.
    pub fn apply(self, applied: AppliedLogin) -> tokio::task::JoinHandle<SwitchReport> {
        tokio::spawn(async move {
            let mut applied = applied.lock().await;
            let mut command = Command::new(super::codex_login::find_codex_program());
            command
                .args(["app-server", "daemon", "restart"])
                .env("CODEX_HOME", &self.codex_dir)
                .env("PATH", super::codex_login::enriched_path());
            let grace = self.interrupt_turns.then_some(SWITCH_GRACE);
            let outcome =
                restart_once(&self.codex_dir, command, self.written_at, grace, &mut applied).await;
            match &outcome {
                Outcome::NotRunning | Outcome::UpToDate => {}
                Outcome::Restarted => {
                    tracing::info!("[CodexDaemon] Đã khởi động lại daemon Codex")
                }
                Outcome::Forced => {
                    tracing::info!("[CodexDaemon] Đã ép khởi động lại daemon Codex đang bận")
                }
                Outcome::Failed(reason) => {
                    tracing::warn!("[CodexDaemon] Không khởi động lại được daemon Codex: {reason}")
                }
            }
            let outdated = match self.written_at.filter(|_| self.switched) {
                Some(written_at) => outdated_processes(
                    &self.codex_dir,
                    written_at,
                    outcome != Outcome::NotRunning,
                ),
                None => vec![],
            };
            report(outcome, &outdated)
        })
    }
}

fn report(outcome: Outcome, outdated: &[(u32, Holder)]) -> SwitchReport {
    const APPLIED: &str =
        "Daemon Codex đã khởi động lại; các phiên terminal đang mở sẽ dùng tài khoản mới.";
    let mut report = SwitchReport::default();
    match outcome {
        Outcome::NotRunning => {}
        Outcome::UpToDate => report.message = Some("Daemon Codex đang dùng đúng tài khoản này.".into()),
        Outcome::Restarted => report.message = Some(APPLIED.into()),
        Outcome::Forced => {
            report.message = Some(APPLIED.into());
            report.warnings.push(
                "Daemon đang bận nên đã bị ép dừng; lượt đang chạy dở (nếu có) bị ngắt, hãy kiểm tra lại phiên đó."
                    .into(),
            );
        }
        Outcome::Failed(reason) => report.warnings.push(format!(
            "Không khởi động lại được daemon Codex ({reason}); các phiên đang mở có thể vẫn dùng tài khoản cũ. \
             Hãy chạy: codex app-server daemon restart"
        )),
    }
    let groups = [Holder::AppServer, Holder::Exec, Holder::Terminal]
        .into_iter()
        .filter_map(|holder| {
            let pids = outdated
                .iter()
                .filter(|(_, h)| *h == holder)
                .map(|(pid, _)| pid.to_string())
                .collect::<Vec<_>>();
            (!pids.is_empty()).then(|| format!("{} (PID {})", holder.label(), pids.join(", ")))
        })
        .collect::<Vec<_>>();
    if !groups.is_empty() {
        report.warnings.push(format!(
            "Các tiến trình sau không đi qua daemon và có thể vẫn dùng tài khoản cũ, hãy đóng rồi mở lại: {}.",
            groups.join("; ")
        ));
    }
    report
}

struct Daemon {
    /// `None` khi daemon đang khởi động và chưa ghi xong `daemon.pid`.
    pid: Option<u32>,
    started_at: SystemTime,
}

/// `daemon.lock` và socket vẫn còn sau khi daemon dừng, nên chỉ dựa vào `daemon.pid`.
fn running_daemon(codex_dir: &Path) -> Option<Daemon> {
    let path = codex_dir.join("app-server-daemon").join("daemon.pid");
    let started_at = std::fs::metadata(&path).ok()?.modified().ok()?;
    let pid = super::agents::read_json(&path)
        .ok()
        .and_then(|record| record["pid"].as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0);
    if pid.is_some_and(|pid| !is_alive(pid)) {
        return None;
    }
    Some(Daemon { pid, started_at })
}

/// Bỏ qua việc khởi động lại nếu lần đổi đăng nhập này đã được áp dụng, để việc chọn lại tài khoản
/// đang dùng không ngắt lượt đang chạy.
async fn restart_once(
    codex_dir: &Path,
    command: Command,
    login_written_at: Option<SystemTime>,
    grace: Option<Duration>,
    applied: &mut Option<SystemTime>,
) -> Outcome {
    let pending = login_written_at.filter(|written_at| applied.is_none_or(|a| *written_at > a));
    let outcome = restart(codex_dir, command, pending, grace).await;
    if pending.is_some() && !matches!(outcome, Outcome::Failed(_)) {
        *applied = pending;
    }
    outcome
}

/// `login_written_at` là `None` khi không có thay đổi nào cần áp dụng.
async fn restart(
    codex_dir: &Path,
    mut command: Command,
    login_written_at: Option<SystemTime>,
    grace: Option<Duration>,
) -> Outcome {
    let Some(daemon) = running_daemon(codex_dir) else {
        return Outcome::NotRunning;
    };
    // Trừ hao 1 giây vì daemon đọc `auth.json` ngay trước khi ghi xong `daemon.pid`.
    let up_to_date = login_written_at
        .is_none_or(|written_at| daemon.started_at > written_at + Duration::from_secs(1));
    if up_to_date {
        return Outcome::UpToDate;
    }

    let child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Outcome::Failed(format!("không chạy được lệnh codex: {e}")),
    };
    // Không đặt kill_on_drop: dừng lệnh giữa chừng có thể khiến daemon tắt mà không chạy lại.
    let output = child.wait_with_output();
    tokio::pin!(output);

    let mut forced = false;
    let mut finished = None;
    if let Some(grace) = grace {
        finished = tokio::time::timeout(grace, &mut output).await.ok();
        if finished.is_none() {
            // Chỉ ép khi vẫn là tiến trình cũ; nếu daemon mới đã chạy thì tiếp tục chờ lệnh xong.
            let current = running_daemon(codex_dir).and_then(|d| d.pid);
            if let Some(pid) = daemon.pid.filter(|pid| current == Some(*pid)) {
                force_stop(pid);
                forced = true;
            }
        }
    }
    if finished.is_none() {
        let limit = if grace.is_some() { FORCED_LIMIT } else { GRACEFUL_LIMIT };
        finished = tokio::time::timeout(limit, &mut output).await.ok();
    }

    match finished {
        None => Outcome::Failed("quá thời gian chờ".into()),
        Some(Err(e)) => Outcome::Failed(e.to_string()),
        Some(Ok(output)) if output.status.success() => {
            if forced {
                Outcome::Forced
            } else {
                Outcome::Restarted
            }
        }
        Some(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Codex ghi cả log chẩn đoán dạng JSON ra stderr; lấy dòng lỗi dành cho người đọc.
            let reason = stderr
                .lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty() && !line.starts_with('{'))
                .map(|line| line.chars().take(200).collect::<String>())
                .unwrap_or_else(|| output.status.to_string());
            Outcome::Failed(reason)
        }
    }
}

#[cfg(unix)]
fn is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Daemon luôn chạy dưới cùng người dùng, nên lỗi EPERM nghĩa là PID đã được cấp cho tiến trình khác.
    // SAFETY: tín hiệu 0 chỉ kiểm tra tiến trình có tồn tại hay không.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0
}

#[cfg(not(unix))]
fn is_alive(_pid: u32) -> bool {
    true
}

/// Lệnh restart đã gửi SIGTERM đầu tiên; Codex coi SIGTERM thứ hai là yêu cầu dừng ngay.
#[cfg(unix)]
fn force_stop(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: `pid` lấy từ `daemon.pid` và vừa được xác nhận vẫn là daemon đang chờ dừng.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

#[cfg(not(unix))]
fn force_stop(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Loại tiến trình tự giữ đăng nhập trong bộ nhớ thay vì dùng daemon.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Holder {
    AppServer,
    Exec,
    Terminal,
}

impl Holder {
    fn label(self) -> &'static str {
        match self {
            Self::AppServer => "máy chủ Codex riêng, thường của VS Code hoặc Codex desktop",
            Self::Exec => "codex exec",
            Self::Terminal => "phiên terminal",
        }
    }
}

/// Phân loại theo tham số dòng lệnh (không gồm tên chương trình).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn classify(args: &[String], daemon_running: bool) -> Option<Holder> {
    const OTHER_COMMANDS: &[&str] = &[
        "app", "archive", "completion", "debug", "delete", "doctor", "exec-server", "execpolicy",
        "features", "login", "logout", "mcp", "plugin", "remote-control", "sandbox", "unarchive",
        "update",
    ];
    let has = |names: &[&str]| args.iter().any(|arg| names.contains(&arg.as_str()));
    if let Some(index) = args.iter().position(|arg| arg == "app-server") {
        let is_tooling = args[index + 1..].iter().any(|arg| {
            matches!(arg.as_str(), "daemon" | "proxy" | "generate-ts" | "generate-json-schema")
        });
        return (!is_tooling).then_some(Holder::AppServer);
    }
    if has(&["exec", "e", "review"]) {
        return Some(Holder::Exec);
    }
    if args.first().is_some_and(|arg| OTHER_COMMANDS.contains(&arg.as_str()))
        || has(&["--cloud", "--remote"])
    {
        return None;
    }
    (!daemon_running || skips_daemon(args)).then_some(Holder::Terminal)
}

/// Các tùy chọn khiến giao diện terminal của Codex tự chạy máy chủ thay vì nối vào daemon.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn skips_daemon(args: &[String]) -> bool {
    let shared_key = |setting: &str| {
        let key = setting.split('=').next().unwrap_or_default().trim();
        key.starts_with("features.")
            || key == "tui.fullscreen_transcript"
            || key == "suppress_unstable_features_warning"
    };
    args.iter().enumerate().any(|(index, arg)| match arg.as_str() {
        "--no-daemon" | "--strict-config" | "--dangerously-bypass-hook-trust" | "-p"
        | "--profile" => true,
        "-c" | "--config" => args.get(index + 1).is_some_and(|setting| !shared_key(setting)),
        other => {
            other.starts_with("--profile=")
                || other.strip_prefix("--config=").is_some_and(|setting| !shared_key(setting))
        }
    })
}

/// Tìm tiến trình Codex cùng `CODEX_HOME` đã chạy từ trước khi đổi đăng nhập.
#[cfg(target_os = "linux")]
fn outdated_processes(
    codex_dir: &Path,
    written_at: SystemTime,
    daemon_running: bool,
) -> Vec<(u32, Holder)> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let codex_dir = canonical(codex_dir);
    let default_dir = dirs::home_dir().map(|home| canonical(&home.join(".codex")));
    let daemon_pid = running_daemon(&codex_dir).and_then(|daemon| daemon.pid);
    let Some(boot_time) = boot_time() else {
        return vec![];
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return vec![];
    };
    let mut found = entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let dir = entry.path();
            // Tiến trình của người dùng khác không đọc được liên kết này nên tự bị bỏ qua.
            let exe = std::fs::read_link(dir.join("exe")).ok()?;
            let name = exe.file_name()?.to_str()?;
            // Codex tự cập nhật xóa tệp cũ nên tên có thể kèm hậu tố của nhân Linux.
            if name.trim_end_matches(" (deleted)") != "codex" || Some(pid) == daemon_pid {
                return None;
            }
            let home = std::fs::read(dir.join("environ"))
                .ok()?
                .split(|byte| *byte == 0)
                .find_map(|entry| {
                    let value = entry.strip_prefix(b"CODEX_HOME=")?;
                    let value = std::str::from_utf8(value).ok()?;
                    (!value.is_empty()).then(|| canonical(Path::new(value)))
                })
                .or_else(|| default_dir.clone())?;
            if home != codex_dir || started_at(&dir, boot_time)? > written_at {
                return None;
            }
            let args = std::fs::read(dir.join("cmdline"))
                .ok()?
                .split(|byte| *byte == 0)
                .skip(1)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect::<Vec<_>>();
            Some((pid, classify(&args, daemon_running)?))
        })
        .collect::<Vec<_>>();
    found.sort_unstable_by_key(|(pid, _)| *pid);
    found
}

/// Chưa hỗ trợ liệt kê tiến trình ngoài Linux; daemon vẫn được khởi động lại như bình thường.
#[cfg(not(target_os = "linux"))]
fn outdated_processes(_: &Path, _: SystemTime, _: bool) -> Vec<(u32, Holder)> {
    vec![]
}

#[cfg(target_os = "linux")]
fn boot_time() -> Option<SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let seconds = stat.lines().find_map(|line| line.strip_prefix("btime "))?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.trim().parse().ok()?))
}

#[cfg(target_os = "linux")]
fn started_at(proc_dir: &Path, boot_time: SystemTime) -> Option<SystemTime> {
    let stat = std::fs::read_to_string(proc_dir.join("stat")).ok()?;
    // Tên tiến trình nằm trong ngoặc và có thể chứa khoảng trắng; `starttime` là trường thứ 22,
    // tức phần tử thứ 20 tính từ sau dấu ngoặc đóng.
    let ticks = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse::<u64>().ok()?;
    // SAFETY: chỉ đọc một hằng số cấu hình của hệ điều hành.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    Some(boot_time + Duration::from_millis(ticks.checked_mul(1000)?.checked_div(per_second)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn classifies_processes_that_keep_their_own_login() {
        for (line, with_daemon, without_daemon) in [
            ("", None, Some(Holder::Terminal)),
            ("--yolo", None, Some(Holder::Terminal)),
            ("resume --last", None, Some(Holder::Terminal)),
            ("--no-daemon", Some(Holder::Terminal), Some(Holder::Terminal)),
            ("--profile work", Some(Holder::Terminal), Some(Holder::Terminal)),
            ("-c model=x", Some(Holder::Terminal), Some(Holder::Terminal)),
            ("-c features.foo=true", None, Some(Holder::Terminal)),
            ("exec hi", Some(Holder::Exec), Some(Holder::Exec)),
            ("app-server", Some(Holder::AppServer), Some(Holder::AppServer)),
            ("-c a=b app-server --x", Some(Holder::AppServer), Some(Holder::AppServer)),
            ("app-server daemon pid-update-loop", None, None),
            ("app-server proxy", None, None),
            ("login", None, None),
            ("--remote ws://host", None, None),
        ] {
            assert_eq!(classify(&args(line), true), with_daemon, "có daemon: {line}");
            assert_eq!(classify(&args(line), false), without_daemon, "không daemon: {line}");
        }
    }

    #[test]
    fn report_lists_interruptions_failures_and_outdated_processes() {
        assert_eq!(report(Outcome::NotRunning, &[]), SwitchReport::default());
        let restarted = report(Outcome::Restarted, &[]);
        assert!(restarted.message.is_some() && restarted.warnings.is_empty());
        let forced = report(
            Outcome::Forced,
            &[(7, Holder::AppServer), (8, Holder::Exec), (9, Holder::AppServer)],
        );
        assert!(forced.message.is_some());
        assert_eq!(forced.warnings.len(), 2);
        assert!(forced.warnings[1].contains("PID 7, 9") && forced.warnings[1].contains("PID 8"));
        let failed = report(Outcome::Failed("hỏng".into()), &[]);
        assert!(failed.message.is_none() && failed.warnings[0].contains("hỏng"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_process_start_time() {
        let started = started_at(Path::new("/proc/self"), boot_time().unwrap()).unwrap();
        let age = SystemTime::now().duration_since(started).unwrap_or_default();
        assert!(age < Duration::from_secs(3600), "{age:?}");
    }

    #[cfg(unix)]
    mod restart_command {
        use super::*;

        struct FakeDaemon {
            dir: PathBuf,
            pid: u32,
        }

        impl FakeDaemon {
            fn start() -> Self {
                let dir = std::env::temp_dir().join(format!("aam-daemon-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(dir.join("app-server-daemon")).unwrap();
                let mut child = Command::new("sleep").arg("30").kill_on_drop(true).spawn().unwrap();
                let pid = child.id().unwrap();
                std::fs::write(
                    dir.join("app-server-daemon/daemon.pid"),
                    serde_json::json!({ "pid": pid }).to_string(),
                )
                .unwrap();
                // Thu hồi tiến trình ngay khi dừng để nó không còn ở trạng thái zombie.
                tokio::spawn(async move { child.wait().await });
                Self { dir, pid }
            }

            async fn restart(&self, script: &str, grace: Duration) -> Outcome {
                let mut command = Command::new("sh");
                command.args(["-c", script]).env("DAEMON_PID", self.pid.to_string());
                restart(&self.dir, command, Some(SystemTime::now()), Some(grace)).await
            }
        }

        impl Drop for FakeDaemon {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        #[tokio::test]
        async fn idle_daemon_restarts_without_force() {
            let daemon = FakeDaemon::start();
            assert_eq!(daemon.restart("exit 0", Duration::from_secs(10)).await, Outcome::Restarted);
            assert!(is_alive(daemon.pid));
        }

        #[tokio::test]
        async fn busy_daemon_is_forced_after_grace() {
            let daemon = FakeDaemon::start();
            let drain = "while kill -0 $DAEMON_PID 2>/dev/null; do sleep 0.05; done";
            assert_eq!(daemon.restart(drain, Duration::from_millis(300)).await, Outcome::Forced);
            assert!(!is_alive(daemon.pid));
        }

        #[tokio::test]
        async fn failure_reports_the_readable_error_line() {
            let daemon = FakeDaemon::start();
            let script = "echo 'Error: lỗi thật' >&2; echo '{\"stage\":\"x\"}' >&2; exit 1";
            assert_eq!(
                daemon.restart(script, Duration::from_secs(10)).await,
                Outcome::Failed("Error: lỗi thật".into())
            );
        }

        #[tokio::test]
        async fn selecting_the_applied_account_again_does_not_restart() {
            let daemon = FakeDaemon::start();
            let command = |script: &str| {
                let mut command = Command::new("sh");
                command.args(["-c", script]);
                command
            };
            let grace = Some(Duration::from_secs(10));
            let first = SystemTime::now();
            let mut applied = None;
            let mut run = async |script: &str, written_at| {
                restart_once(&daemon.dir, command(script), Some(written_at), grace, &mut applied).await
            };
            // Lần thất bại không được tính là đã áp dụng.
            assert!(matches!(run("exit 1", first).await, Outcome::Failed(_)));
            assert_eq!(run("exit 0", first).await, Outcome::Restarted);
            assert_eq!(run("exit 9", first).await, Outcome::UpToDate);
            let next = first + Duration::from_millis(1);
            assert_eq!(run("exit 0", next).await, Outcome::Restarted);
        }

        #[tokio::test]
        async fn skips_daemon_that_is_stopped_or_already_current() {
            let daemon = FakeDaemon::start();
            let must_not_run = || {
                let mut command = Command::new("sh");
                command.args(["-c", "exit 9"]);
                command
            };
            let grace = Some(Duration::from_secs(10));
            let before = SystemTime::now() - Duration::from_secs(60);
            for written_at in [None, Some(before)] {
                assert_eq!(
                    restart(&daemon.dir, must_not_run(), written_at, grace).await,
                    Outcome::UpToDate
                );
            }
            force_stop(daemon.pid);
            while is_alive(daemon.pid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                restart(&daemon.dir, must_not_run(), Some(SystemTime::now()), grace).await,
                Outcome::NotRunning
            );
        }
    }
}

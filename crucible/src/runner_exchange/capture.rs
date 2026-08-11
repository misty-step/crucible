use super::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitStopReason {
    Completed,
    OutputLimit,
    Timeout,
    MemoryLimit,
    CpuLimit,
    StorageLimit,
    MonitorUnavailable,
}

pub(super) struct WaitOutcome {
    pub(super) status: ExitStatus,
    pub(super) exit_code: Option<i32>,
    pub(super) reason: WaitStopReason,
}

impl WaitOutcome {
    fn new(status: ExitStatus, reason: WaitStopReason) -> Self {
        let exit_code = status.code();
        Self {
            status,
            exit_code,
            reason,
        }
    }
}

pub(super) fn wait_bounded(
    child: &mut Child,
    timeout_ms: u64,
    cpu_millicores: u64,
    memory_limit_mb: u64,
    storage_limit_bytes: u64,
    workspace: &Path,
    output_exceeded: &AtomicBool,
) -> Result<WaitOutcome> {
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(timeout_ms))
        .context("timeout arithmetic overflow")?;
    let memory_limit_bytes = memory_limit_mb.saturating_mul(1024 * 1024);
    let cpu_budget_ms = cpu_millicores.saturating_mul(timeout_ms) / 1_000;
    let mut missing_monitor = 0u8;
    loop {
        if let Some((status, final_snapshot)) = try_wait_with_usage(child)? {
            let reason = if final_snapshot.rss_bytes > memory_limit_bytes {
                WaitStopReason::MemoryLimit
            } else if final_snapshot.cpu_ms > cpu_budget_ms.max(1) {
                WaitStopReason::CpuLimit
            } else {
                match workspace_size(workspace) {
                    Ok(bytes) if bytes > storage_limit_bytes => WaitStopReason::StorageLimit,
                    Ok(_) => WaitStopReason::Completed,
                    Err(_) => WaitStopReason::MonitorUnavailable,
                }
            };
            return Ok(WaitOutcome::new(status, reason));
        }
        if output_exceeded.load(Ordering::Acquire) {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::OutputLimit));
        }
        let Some(snapshot) = process_group_snapshot(child.id()) else {
            missing_monitor = missing_monitor.saturating_add(1);
            if missing_monitor >= 10 {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::MonitorUnavailable));
            }
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        missing_monitor = 0;
        if snapshot.rss_bytes > memory_limit_bytes {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::MemoryLimit));
        }
        if snapshot.cpu_ms > cpu_budget_ms.max(1) {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::CpuLimit));
        }
        match workspace_size(workspace) {
            Ok(bytes) if bytes > storage_limit_bytes => {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::StorageLimit));
            }
            Ok(_) => {}
            Err(_) => {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::MonitorUnavailable));
            }
        }
        if Instant::now() >= deadline {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::Timeout));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn try_wait_with_usage(child: &mut Child) -> Result<Option<(ExitStatus, ProcessSnapshot)>> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        let mut status = 0;
        let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
        let waited = unsafe {
            libc::wait4(
                child.id() as libc::pid_t,
                &mut status,
                libc::WNOHANG,
                &mut usage,
            )
        };
        if waited == 0 {
            return Ok(None);
        }
        if waited < 0 {
            return Err(std::io::Error::last_os_error()).context("waiting for runner usage");
        }
        let user_ms = timeval_ms(usage.ru_utime);
        let system_ms = timeval_ms(usage.ru_stime);
        #[cfg(target_os = "macos")]
        let rss_bytes = usage.ru_maxrss.max(0) as u64;
        #[cfg(not(target_os = "macos"))]
        let rss_bytes = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);
        Ok(Some((
            ExitStatus::from_raw(status),
            ProcessSnapshot {
                rss_bytes,
                cpu_ms: user_ms.saturating_add(system_ms),
            },
        )))
    }
    #[cfg(not(unix))]
    {
        Ok(child.try_wait()?.map(|status| {
            (
                status,
                ProcessSnapshot {
                    rss_bytes: 0,
                    cpu_ms: 0,
                },
            )
        }))
    }
}

#[cfg(unix)]
fn timeval_ms(value: libc::timeval) -> u64 {
    (value.tv_sec.max(0) as u64)
        .saturating_mul(1_000)
        .saturating_add((value.tv_usec.max(0) as u64) / 1_000)
}

fn terminate_process_group(child: &mut Child) -> Result<ExitStatus> {
    kill_process_tree(child.id());
    kill_process_group(child.id());
    let _ = child.kill();
    child
        .wait()
        .context("waiting for terminated runner process")
}

fn kill_process_tree(root: u32) {
    #[cfg(unix)]
    {
        let Ok(output) = Command::new("ps").args(["-axo", "pid=,ppid="]).output() else {
            return;
        };
        let Ok(text) = String::from_utf8(output.stdout) else {
            return;
        };
        let mut parents = vec![root];
        let mut descendants = Vec::new();
        for _ in 0..32 {
            let mut changed = false;
            for line in text.lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.len() != 2 {
                    continue;
                }
                let (Ok(pid), Ok(ppid)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>())
                else {
                    continue;
                };
                if parents.contains(&ppid) && !parents.contains(&pid) {
                    parents.push(pid);
                    descendants.push(pid);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for pid in descendants.into_iter().rev() {
            unsafe {
                let _ = libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

struct ProcessSnapshot {
    rss_bytes: u64,
    cpu_ms: u64,
}

#[cfg(target_os = "linux")]
fn process_group_snapshot(root: u32) -> Option<ProcessSnapshot> {
    let clock_ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if clock_ticks <= 0 || page_size <= 0 {
        return None;
    }
    let mut found = false;
    let mut rss_bytes = 0u64;
    let mut cpu_ticks = 0u64;
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(_) => continue,
        };
        let Some(fields) = stat
            .rfind(')')
            .map(|end| stat[end + 1..].split_whitespace().collect::<Vec<_>>())
        else {
            continue;
        };
        if fields.len() <= 21 {
            continue;
        }
        let (Ok(user_ticks), Ok(system_ticks), Ok(rss_pages)) = (
            fields[11].parse::<u64>(),
            fields[12].parse::<u64>(),
            fields[21].parse::<i64>(),
        ) else {
            continue;
        };
        found = true;
        cpu_ticks = cpu_ticks.saturating_add(user_ticks.saturating_add(system_ticks));
        rss_bytes =
            rss_bytes.saturating_add((rss_pages.max(0) as u64).saturating_mul(page_size as u64));
        if let Ok(children) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
            pending.extend(
                children
                    .split_whitespace()
                    .filter_map(|child| child.parse::<u32>().ok()),
            );
        }
    }
    found.then_some(ProcessSnapshot {
        rss_bytes,
        cpu_ms: cpu_ticks.saturating_mul(1_000) / clock_ticks as u64,
    })
}

#[cfg(not(target_os = "linux"))]
fn process_group_snapshot(pid: u32) -> Option<ProcessSnapshot> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,pgid=,rss=,cputime="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut found = false;
    let mut rss_bytes = 0u64;
    let mut cpu_ms = 0u64;
    for line in String::from_utf8(output.stdout).ok()?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let Ok(group) = fields[1].parse::<u32>() else {
            continue;
        };
        if group != pid {
            continue;
        }
        found = true;
        rss_bytes = rss_bytes.saturating_add(fields[2].parse::<u64>().ok()?.saturating_mul(1024));
        cpu_ms = cpu_ms.saturating_add(parse_cpu_time_ms(fields[3])?);
    }
    found.then_some(ProcessSnapshot { rss_bytes, cpu_ms })
}

#[cfg(not(target_os = "linux"))]
fn parse_cpu_time_ms(value: &str) -> Option<u64> {
    let fields: Vec<_> = value.split(':').collect();
    let (hours, minutes, seconds) = match fields.as_slice() {
        [minutes, seconds] => (0u64, minutes.parse::<u64>().ok()?, *seconds),
        [hours, minutes, seconds] => (
            hours.parse::<u64>().ok()?,
            minutes.parse::<u64>().ok()?,
            *seconds,
        ),
        _ => return None,
    };
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let fraction_digits = fraction.chars().take(3).collect::<String>();
    let fraction_value = fraction_digits
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(10u64.pow(3u32.saturating_sub(fraction_digits.len() as u32)));
    Some(
        hours
            .saturating_mul(3_600_000)
            .saturating_add(minutes.saturating_mul(60_000))
            .saturating_add(whole.parse::<u64>().ok()?.saturating_mul(1_000))
            .saturating_add(fraction_value),
    )
}

pub(super) fn read_stdin_bounded(max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take((max as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max {
        bail!("stdin request exceeds {max} bytes");
    }
    Ok(bytes)
}

pub(super) struct Captured {
    pub(super) bytes: Vec<u8>,
    pub(super) total_bytes: u64,
    pub(super) exceeded: bool,
    pub(super) diagnostic: Option<String>,
}

impl Captured {
    fn failed(message: &str) -> Self {
        Self {
            bytes: Vec::new(),
            total_bytes: 0,
            exceeded: false,
            diagnostic: Some(message.to_string()),
        }
    }
}

pub(super) fn spawn_capture<R: Read + Send + 'static>(
    reader: R,
    max: usize,
    output_total: Arc<AtomicU64>,
    output_exceeded: Arc<AtomicBool>,
) -> Receiver<Captured> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(read_stream_bounded(
            reader,
            max,
            output_total,
            output_exceeded,
        ));
    });
    receiver
}

pub(super) fn receive_capture(receiver: Receiver<Captured>, stream: &str) -> Captured {
    receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_else(|_| {
            Captured::failed(&format!(
                "{stream} pipe did not close after process-group cleanup"
            ))
        })
}

fn read_stream_bounded<R: Read>(
    mut reader: R,
    max: usize,
    output_total: Arc<AtomicU64>,
    output_exceeded: Arc<AtomicBool>,
) -> Captured {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut total = 0u64;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                let aggregate = output_total
                    .fetch_add(n as u64, Ordering::AcqRel)
                    .saturating_add(n as u64);
                if bytes.len() < max {
                    bytes.extend_from_slice(&buffer[..(max - bytes.len()).min(n)]);
                }
                if aggregate > max as u64 {
                    output_exceeded.store(true, Ordering::Release);
                    return Captured {
                        bytes,
                        total_bytes: total,
                        exceeded: true,
                        diagnostic: None,
                    };
                }
            }
            Err(error) => {
                return Captured {
                    bytes,
                    total_bytes: total,
                    exceeded: false,
                    diagnostic: Some(error.to_string()),
                }
            }
        }
    }
    Captured {
        bytes,
        total_bytes: total,
        exceeded: output_exceeded.load(Ordering::Acquire),
        diagnostic: None,
    }
}

pub(super) fn diagnostic(captured: &Captured) -> String {
    captured.diagnostic.clone().unwrap_or_else(|| {
        String::from_utf8_lossy(&captured.bytes)
            .chars()
            .take(MAX_DIAGNOSTIC_BYTES)
            .collect()
    })
}
pub(super) fn elapsed_ms(started: Instant) -> u64 {
    started
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
        .max(1)
}

#[cfg(test)]
pub(super) fn write_transcript(path: &Path, stdout: &[u8], stderr: &[u8]) -> Result<()> {
    let mut budget = StorageBudget {
        limit: u64::MAX,
        used: 0,
    };
    write_transcript_bounded(path, stdout, stderr, &mut budget)
}

pub(super) fn write_transcript_bounded(
    path: &Path,
    stdout: &[u8],
    stderr: &[u8],
    budget: &mut StorageBudget,
) -> Result<()> {
    let workspace = path
        .parent()
        .and_then(Path::parent)
        .context("transcript path has no workspace")?;
    let parent = path.parent().context("transcript path has no parent")?;
    ensure_no_symlink_path(parent, workspace)?;
    std::fs::create_dir_all(parent)?;
    ensure_no_symlink_path(path, workspace)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW).mode(0o400);
    let file = options.open(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))?;
    let mut writer = BudgetWriter {
        writer: file,
        budget,
    };
    serde_json::to_writer(
        &mut writer,
        &json!({
            "stdout": String::from_utf8_lossy(stdout),
            "stderr": String::from_utf8_lossy(stderr),
            "stdout_bytes_b64": base64_encode(stdout),
            "stderr_bytes_b64": base64_encode(stderr),
        }),
    )?;
    writer.write_all(b"\n")?;
    writer.writer.sync_all()?;
    Ok(())
}

pub(super) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(first >> 2) as usize] as char);
        output.push(TABLE[((first & 0x03) << 4 | second >> 4) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((second & 0x0f) << 2 | third >> 6) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

pub(super) fn transcript_reference(root: &Path, path: &Path) -> EvidenceReference {
    EvidenceReference {
        kind: "transcript".to_string(),
        path: path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/"),
        sha256: sha256_file(path).unwrap_or_else(|_| "0".repeat(64)),
        media_type: "application/json".to_string(),
    }
}

#[cfg(test)]
mod tests;

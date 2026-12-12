use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static LEVEL: AtomicU8 = AtomicU8::new(1); // 0=error 1=warn 2=info 3=debug
static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn init(level: &str, file: &str) {
    // Windows 控制台默认 GBK，中文日志会乱码：把输出代码页切成 UTF-8。
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleOutputCP(65001);
    }
    let lv = match level {
        "debug" => 3,
        "info" => 2,
        "warn" => 1,
        _ => 0,
    };
    LEVEL.store(lv, Ordering::Relaxed);
    if !file.is_empty() {
        if let Some(parent) = std::path::Path::new(file).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
            *FILE.lock().unwrap() = Some(f);
        }
    }
}

fn stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let ms = now.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        y,
        mo,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        ms
    )
}

///  Howard Hinnant 的 days→(y,m,d) 算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn emit(level: &str, msg: &str) {
    let line = format!("[{}] [{}] {}", stamp(), level.to_uppercase(), msg);
    println!("{}", line);
    let mut guard = FILE.lock().unwrap();
    if let Some(f) = guard.as_mut() {
        let _ = writeln!(f, "{}", line);
        let _ = f.flush();
    }
}

pub fn debug(msg: &str) {
    if LEVEL.load(Ordering::Relaxed) >= 3 {
        emit("debug", msg);
    }
}
pub fn info(msg: &str) {
    if LEVEL.load(Ordering::Relaxed) >= 2 {
        emit("info", msg);
    }
}
pub fn warn(msg: &str) {
    if LEVEL.load(Ordering::Relaxed) >= 1 {
        emit("warn", msg);
    }
}
#[allow(dead_code)]
pub fn error(msg: &str) {
    emit("error", msg);
}

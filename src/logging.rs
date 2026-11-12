use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use chrono::{DateTime, FixedOffset, Utc};

#[derive(Clone)]
pub struct FileLogger {
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl FileLogger {
    pub fn in_directory(directory: impl AsRef<Path>) -> std::io::Result<Self> {
        let directory = directory.as_ref();
        fs::create_dir_all(directory)?;
        let path = directory.join("tcp-forwarder.log");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, level: &str, message: &str) -> io::Result<()> {
        let timestamp = format_beijing_time(SystemTime::now());
        let line = format!("{timestamp} [{level}] {message}\n");
        let mut file = self
            .file
            .lock()
            .map_err(|_| io::Error::other("日志文件锁已损坏"))?;
        file.write_all(line.as_bytes())?;
        file.flush()
    }
}

fn format_beijing_time(time: SystemTime) -> String {
    let offset = FixedOffset::east_opt(8 * 60 * 60).expect("北京时间偏移量有效");
    DateTime::<Utc>::from(time)
        .with_timezone(&offset)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::format_beijing_time;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn formats_timestamp_in_beijing_time() {
        let time = UNIX_EPOCH + Duration::from_secs(1_794_385_629);

        assert_eq!(format_beijing_time(time), "2026-11-11 16:27:09 +08:00");
    }

    #[test]
    fn beijing_time_rolls_over_to_next_year() {
        // 2025-12-31 16:00:00 UTC。
        let time = UNIX_EPOCH + Duration::from_secs(1_767_196_800);

        assert_eq!(format_beijing_time(time), "2026-01-01 00:00:00 +08:00");
    }
}

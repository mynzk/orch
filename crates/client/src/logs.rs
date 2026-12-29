//! 日志文件。应用从访达打开时没有终端，daemon 又是它在后台拉起来的，出了问题只能靠这里查。
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub const DESKTOP_LOG: &str = "desktop.log";
pub(crate) const DAEMON_LOG: &str = "daemon.log";
/// 打开时已经超过这个大小就另起一份，旧的只留最近一份
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

pub fn log_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// 打开一份日志，接在后面写
pub fn open_log(data_dir: &Path, name: &str) -> io::Result<File> {
    let dir = log_dir(data_dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        fs::rename(&path, dir.join(format!("{name}.old")))?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn a_log_is_appended_to_and_starts_over_once_it_is_too_big() {
        let data_dir = std::env::temp_dir().join(format!("orch-logs-{}", uuid::Uuid::new_v4()));
        for line in ["one\n", "two\n"] {
            open_log(&data_dir, "a.log").unwrap().write_all(line.as_bytes()).unwrap();
        }
        let path = log_dir(&data_dir).join("a.log");
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");

        File::options().write(true).open(&path).unwrap().set_len(MAX_LOG_BYTES + 1).unwrap();
        open_log(&data_dir, "a.log").unwrap().write_all(b"three\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "three\n");
        assert_eq!(fs::metadata(log_dir(&data_dir).join("a.log.old")).unwrap().len(), MAX_LOG_BYTES + 1);
        fs::remove_dir_all(&data_dir).unwrap();
    }
}

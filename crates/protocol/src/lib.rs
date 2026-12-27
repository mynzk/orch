pub mod events;
pub mod models;
pub mod rpc;

pub use events::*;
pub use models::*;
pub use rpc::*;

/// 协议版本号，客户端 Hello 握手时强校验
pub const PROTOCOL_VERSION: u32 = 1;
/// 任务标题最多保留的字符数，更长的截断并补省略号
const TITLE_MAX_CHARS: usize = 100;

/// 用任务的第一个问题生成标题：折叠所有空白（含换行）成单个空格，过长则截断。
///
/// 界面按可用宽度再做省略，这里的上限只是防止把整段长文当标题存下来。
pub fn title_from_prompt(prompt: &str) -> String {
    let mut words = prompt.split_whitespace();
    let mut title = String::new();
    let mut chars = 0;
    while let Some(word) = words.next() {
        if !title.is_empty() {
            title.push(' ');
            chars += 1;
        }
        for c in word.chars() {
            if chars >= TITLE_MAX_CHARS {
                title.push('…');
                return title;
            }
            title.push(c);
            chars += 1;
        }
        if chars >= TITLE_MAX_CHARS && words.clone().next().is_some() {
            title.push('…');
            return title;
        }
    }
    title
}

/// 可执行文件的指纹：文件长度加内容哈希（FNV-1a）。
///
/// daemon 启动时给自己算一份，握手时带给客户端；客户端拿它和自带的 daemon 比对，
/// 不一样就说明后台跑的不是这一版，需要重启。只用于判断「是不是同一个文件」，不涉及安全。
pub fn binary_fingerprint(path: &std::path::Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in &bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(format!("{}-{hash:016x}", bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_the_whole_question_on_one_line() {
        assert_eq!(
            title_from_prompt("  深圳今天天气适合\n出游吗？\t顺便看看明天  "),
            "深圳今天天气适合 出游吗？ 顺便看看明天"
        );
        assert_eq!(title_from_prompt(" \n "), "");
    }

    #[test]
    fn long_questions_are_cut_with_an_ellipsis() {
        let long = "问".repeat(TITLE_MAX_CHARS + 20);
        let title = title_from_prompt(&long);
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1);
        assert!(title.ends_with('…'));

        // 刚好到上限的不加省略号
        let exact = "a".repeat(TITLE_MAX_CHARS);
        assert_eq!(title_from_prompt(&exact), exact);

        // 截断点落在词间空格上时不留尾随空格
        let words = format!("{} tail", "b".repeat(TITLE_MAX_CHARS));
        assert_eq!(title_from_prompt(&words), format!("{}…", "b".repeat(TITLE_MAX_CHARS)));
    }

    #[test]
    fn fingerprint_follows_the_file_contents_not_its_location() {
        let dir = std::env::temp_dir().join(format!("orch-fp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let a = binary_fingerprint(&write("a", b"daemon v1")).unwrap();
        let copy = binary_fingerprint(&write("copy-of-a", b"daemon v1")).unwrap();
        let b = binary_fingerprint(&write("b", b"daemon v2")).unwrap();
        assert_eq!(a, copy);
        assert_ne!(a, b);
        assert!(binary_fingerprint(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

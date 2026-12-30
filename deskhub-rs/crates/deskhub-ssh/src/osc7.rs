//! OSC 7 终端当前工作目录跟踪解析器（`\x1b]7;file://<host><path>\x07` 或 `\x1b\\`）。
//! 让终端 `cd` 自动联动 SFTP 目录面板与 AI 运维工作目录。

#[derive(Debug, Default)]
pub struct Osc7Tracker {
    buf: String,
    last_cwd: Option<String>,
}

impl Osc7Tracker {
    /// 喂入终端原始输出片段，若解析到新的目录路径则返回 `Some(new_cwd)`。
    pub fn feed(&mut self, chunk: &str) -> Option<String> {
        self.buf.push_str(chunk);
        // 防止无 OSC 7 时缓冲区无限增长
        if self.buf.len() > 8192 {
            let cut = self.buf.len() - 1024;
            let mut idx = cut;
            while !self.buf.is_char_boundary(idx) && idx < self.buf.len() {
                idx += 1;
            }
            self.buf.drain(..idx);
        }

        let mut latest = None;
        loop {
            let osc7_pos = self.buf.find("\x1b]7;");
            let osc1337_pos = self.buf.find("\x1b]1337;CurrentDir=");
            let (start, prefix_len, is_1337) = match (osc7_pos, osc1337_pos) {
                (Some(a), Some(b)) if b < a => (b, 18, true),
                (Some(a), _) => (a, 4, false),
                (None, Some(b)) => (b, 18, true),
                (None, None) => break,
            };
            let after = &self.buf[start + prefix_len..];
            let bel_pos = after.find('\x07');
            let st_pos = after.find("\x1b\\");
            let (end_rel, term_len) = match (bel_pos, st_pos) {
                (Some(a), Some(b)) => {
                    if a < b {
                        (a, 1)
                    } else {
                        (b, 2)
                    }
                }
                (Some(a), None) => (a, 1),
                (None, Some(b)) => (b, 2),
                (None, None) => {
                    // 半包，截断前缀等待下一个 chunk
                    if start > 0 {
                        self.buf.drain(..start);
                    }
                    break;
                }
            };

            let payload = after[..end_rel].to_string();
            self.buf.drain(..start + prefix_len + end_rel + term_len);

            let parsed = if is_1337 {
                let d = percent_decode(payload.trim());
                if d.starts_with('/') { Some(d) } else { None }
            } else {
                parse_osc7_uri(&payload)
            };

            if let Some(path) = parsed
                && self.last_cwd.as_deref() != Some(path.as_str())
            {
                self.last_cwd = Some(path.clone());
                latest = Some(path);
            }
        }
        latest
    }

    pub fn last_cwd(&self) -> Option<&str> {
        self.last_cwd.as_deref()
    }
}

pub fn parse_osc7_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let encoded_path = &rest[slash..];
    let decoded = percent_decode(encoded_path);
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_cwd_across_split_chunks_and_decodes_utf8() {
        let mut tracker = Osc7Tracker::default();
        assert_eq!(tracker.feed("user@srv:~$ \x1b]7;file://web-01/var/www/"), None);
        assert_eq!(
            tracker.feed("%E9%85%8D%E7%BD%AE\x07prompt$ "),
            Some("/var/www/配置".to_string())
        );
        // 重复相同路径不重复触发
        assert_eq!(
            tracker.feed("\x1b]7;file://web-01/var/www/%E9%85%8D%E7%BD%AE\x1b\\"),
            None
        );
        assert_eq!(
            tracker.feed("\x1b]7;file://web-01/etc/nginx\x1b\\"),
            Some("/etc/nginx".to_string())
        );
    }

    #[test]
    fn extracts_iterm2_osc1337_current_dir_and_mixed_sequences() {
        let mut tracker = Osc7Tracker::default();
        assert_eq!(tracker.feed("root@box:~# \x1b]1337;CurrentDir=/opt/"), None);
        assert_eq!(
            tracker.feed("app%20prod\x07$ "),
            Some("/opt/app prod".to_string())
        );
        // 重复相同目录不重复触发
        assert_eq!(tracker.feed("\x1b]1337;CurrentDir=/opt/app%20prod\x1b\\"), None);
        // 混合 OSC 7 与 OSC 1337，按先后顺序取最新
        assert_eq!(
            tracker.feed("\x1b]7;file://box/srv/a\x07\x1b]1337;CurrentDir=/srv/b\x07"),
            Some("/srv/b".to_string())
        );
        assert_eq!(tracker.last_cwd(), Some("/srv/b"));
    }
}

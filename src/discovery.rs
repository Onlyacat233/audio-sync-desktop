//! 自动发现编解码与发现列表（对应 Android `core/Discovery.kt` 的纯逻辑部分）。

/// BEACON 名称字段允许的最大 UTF-8 字节数。
pub const MAX_NAME_BYTES: usize = 32;

/// BEACON 负载：audioPort(u16) + nameLen(u8) + name(UTF-8 ≤32 字节)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeaconPayload {
    pub audio_port: u16,
    pub name: String,
}

/// 源端地址（手动输入解析或发现得到）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

/// 按完整 UTF-8 字符截断，不超过 `max_bytes`，绝不截断多字节字符。
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let limit = max_bytes.min(1024);
    let mut bytes = 0;
    let mut out = String::new();
    for ch in s.chars() {
        let len = ch.len_utf8();
        if bytes + len > limit {
            break;
        }
        out.push(ch);
        bytes += len;
    }
    out
}

/// 编码 BEACON 负载（小端序端口、u8 名称长度、UTF-8 名称按 32 字节截断）。
pub fn encode_beacon_payload(audio_port: u16, name: &str) -> Vec<u8> {
    let truncated = truncate_utf8(name, MAX_NAME_BYTES);
    let name_bytes = truncated.as_bytes();
    let mut out = Vec::with_capacity(3 + name_bytes.len());
    out.extend_from_slice(&audio_port.to_le_bytes());
    out.push(name_bytes.len() as u8);
    out.extend_from_slice(name_bytes);
    out
}

/// 解码 BEACON 负载；长度不足/越界、名称超限、端口为 0 或长度不匹配均返回 None。
pub fn decode_beacon_payload(data: &[u8]) -> Option<BeaconPayload> {
    if data.len() < 3 {
        return None;
    }
    let audio_port = u16::from_le_bytes([data[0], data[1]]);
    let name_len = data[2] as usize;
    if name_len > MAX_NAME_BYTES || data.len() != 3 + name_len {
        return None;
    }
    if audio_port == 0 {
        return None;
    }
    let name = String::from_utf8_lossy(&data[3..3 + name_len]).into_owned();
    Some(BeaconPayload { audio_port, name })
}

/// 解析手动输入地址："IP" 或 "IP:端口"（默认 57421）。仅接受合法 IPv4。
pub fn parse_manual_address(input: &str, default_port: u16) -> Option<HostPort> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let colon_count = s.chars().filter(|&c| c == ':').count();
    if colon_count > 1 {
        return None;
    }
    let (host_part, port_part) = if colon_count == 1 {
        let idx = s.find(':')?;
        (s[..idx].trim(), Some(s[idx + 1..].trim()))
    } else {
        (s, None)
    };
    if !is_valid_ipv4(host_part) {
        return None;
    }
    let port = if let Some(p) = port_part {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let v: u32 = p.parse().ok()?;
        if !(1..=65535).contains(&v) {
            return None;
        }
        v as u16
    } else {
        if default_port == 0 {
            return None;
        }
        default_port
    };
    Some(HostPort {
        host: host_part.to_string(),
        port,
    })
}

fn is_valid_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    for part in parts {
        if part.is_empty() || part.len() > 3 || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let Ok(v) = part.parse::<u32>() else {
            return false;
        };
        if v > 255 {
            return false;
        }
    }
    true
}

/// 已发现的源端快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSource {
    pub name: String,
    pub host: String,
    pub audio_port: u16,
    pub session_id: u64,
    pub last_seen_us: i64,
}

impl DiscoveredSource {
    /// "host:audioPort" 形式的连接/展示地址。
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.audio_port)
    }
}

/// 接收端发现列表（纯逻辑）：按 IP+sessionId 去重，最多 16 项，3s 未收到信标过期。
pub struct DiscoveredSourceList {
    max_entries: usize,
    ttl_us: i64,
    entries: Vec<DiscoveredSource>,
}

impl Default for DiscoveredSourceList {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveredSourceList {
    pub fn new() -> Self {
        Self {
            max_entries: 16,
            ttl_us: 3_000_000,
            entries: Vec::new(),
        }
    }

    /// 插入或更新一项：同 host + sessionId 视为同一源；超容量淘汰最久未见的项。
    pub fn upsert(&mut self, source: DiscoveredSource) -> Vec<DiscoveredSource> {
        if let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.host == source.host && e.session_id == source.session_id)
        {
            self.entries[idx] = source;
        } else {
            self.entries.push(source);
        }
        while self.entries.len() > self.max_entries {
            let mut oldest_idx = 0;
            let mut oldest_seen = i64::MAX;
            for (i, e) in self.entries.iter().enumerate() {
                if e.last_seen_us < oldest_seen {
                    oldest_seen = e.last_seen_us;
                    oldest_idx = i;
                }
            }
            self.entries.remove(oldest_idx);
        }
        self.snapshot()
    }

    /// 移除超过 ttl 未收到信标的条目，并返回剩余快照。
    pub fn expire(&mut self, now_us: i64) -> Vec<DiscoveredSource> {
        let ttl = self.ttl_us;
        self.entries.retain(|e| now_us - e.last_seen_us <= ttl);
        self.snapshot()
    }

    /// 按 last_seen_us 降序返回不可变副本（最近出现的源排在前面）。
    pub fn snapshot(&self) -> Vec<DiscoveredSource> {
        let mut v = self.entries.clone();
        v.sort_by(|a, b| b.last_seen_us.cmp(&a.last_seen_us));
        v
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_roundtrip_and_limits() {
        let raw = encode_beacon_payload(57421, "客厅电脑");
        let b = decode_beacon_payload(&raw).unwrap();
        assert_eq!(b.audio_port, 57421);
        assert_eq!(b.name, "客厅电脑");
        // 长名称按完整 UTF-8 字符截断到 ≤32 字节：10 个汉字 = 30 字节
        let long = "一二三四五六七八九十十一";
        let raw = encode_beacon_payload(57421, long);
        assert!(raw.len() <= 3 + 32);
        let b = decode_beacon_payload(&raw).unwrap();
        assert_eq!(b.name, "一二三四五六七八九十");
        // 端口 0 / 长度不匹配拒绝
        assert!(decode_beacon_payload(&[0, 0, 0]).is_none());
        assert!(decode_beacon_payload(&[1, 2, 5, b'a']).is_none());
        assert!(decode_beacon_payload(&[1, 2, 1, b'a', b'b']).is_none());
    }

    #[test]
    fn manual_address_parsing() {
        assert_eq!(
            parse_manual_address(" 192.168.1.10 ", 57421),
            Some(HostPort { host: "192.168.1.10".into(), port: 57421 })
        );
        assert_eq!(
            parse_manual_address("192.168.1.10:6000", 57421),
            Some(HostPort { host: "192.168.1.10".into(), port: 6000 })
        );
        assert!(parse_manual_address("", 57421).is_none());
        assert!(parse_manual_address("999.1.1.1", 57421).is_none());
        assert!(parse_manual_address("192.168.1.10:0", 57421).is_none());
        assert!(parse_manual_address("192.168.1.10:70000", 57421).is_none());
        assert!(parse_manual_address("192.168.1.10:", 57421).is_none());
        assert!(parse_manual_address("::1", 57421).is_none());
        assert!(parse_manual_address("abc", 57421).is_none());
    }

    #[test]
    fn discovered_list_dedupes_expires_and_orders() {
        let mut list = DiscoveredSourceList::new();
        let mk = |host: &str, sid: u64, ts: i64| DiscoveredSource {
            name: "源".into(),
            host: host.into(),
            audio_port: 57421,
            session_id: sid,
            last_seen_us: ts,
        };
        list.upsert(mk("10.0.0.1", 1, 100));
        list.upsert(mk("10.0.0.1", 1, 200));
        assert_eq!(list.snapshot().len(), 1);
        let s = list.upsert(mk("10.0.0.2", 2, 300));
        assert_eq!(s[0].host, "10.0.0.2");
        // 最后一项 3s 未更新后全部过期
        assert_eq!(list.expire(300 + 3_000_001).len(), 0);
    }
}

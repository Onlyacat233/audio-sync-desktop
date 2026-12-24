//! 小工具：轻量随机数、会话 ID、设备 ID 与十六进制格式化。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static STATE: AtomicU64 = AtomicU64::new(0);

fn next_u64() -> u64 {
    let mut cur = STATE.load(Ordering::Relaxed);
    if cur == 0 {
        // 初始化种子：系统时间 + 进程号 + 地址熵
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        let pid = std::process::id() as u64;
        let addr = &cur as *const u64 as u64;
        cur = nanos ^ (pid << 32) ^ addr.rotate_left(17) ^ 0xA076_1D64_78BD_642F;
        if cur == 0 {
            cur = 0x9E37_79B9_7F4A_7C15;
        }
    }
    // splitmix64
    let next = cur.wrapping_add(0x9E37_79B9_7F4A_7C15);
    STATE.store(next, Ordering::Relaxed);
    let mut z = next;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 生成非 0 的随机会话 ID（64 位）。
pub fn new_session_id() -> u64 {
    loop {
        let v = next_u64();
        if v != 0 {
            return v;
        }
    }
}

/// 生成 16 字节随机设备 ID（HELLO 中上报，源端据此复用槽位）。
pub fn random_device_id() -> [u8; 16] {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&next_u64().to_le_bytes());
    id[8..].copy_from_slice(&next_u64().to_le_bytes());
    id
}

/// 字节数组转小写十六进制字符串。
pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

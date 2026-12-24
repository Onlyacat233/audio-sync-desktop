//! 单调时钟（微秒）。全链路（采集时间戳、时钟同步、播放调度）统一使用进程内单调时间。

use std::sync::OnceLock;
use std::time::Instant;

static BASE: OnceLock<Instant> = OnceLock::new();

/// 返回微秒级单调时间戳（相对进程首次调用时刻），不受系统墙钟跳变影响。
pub fn now_us() -> i64 {
    let base = BASE.get_or_init(Instant::now);
    base.elapsed().as_micros() as i64
}

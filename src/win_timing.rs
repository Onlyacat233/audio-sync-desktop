//! Windows 定时与线程优先级辅助：减少音频播放/收包线程被系统调度延迟导致的偶发卡顿与爆音。
//!
//! - [`HighResTimerGuard`]：在守卫生命周期内把系统定时器精度提升到 1ms（timeBeginPeriod(1)），
//!   释放时恢复（timeEndPeriod(1)）；避免默认 15.6ms 粒度让 1~4ms 的 sleep 变成十几毫秒。
//! - [`set_current_thread_time_critical`] / [`set_current_thread_highest`]：提升当前线程调度优先级。

use std::ffi::c_void;

const THREAD_PRIORITY_HIGHEST: i32 = 2;
const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThread() -> *mut c_void;
    fn SetThreadPriority(h_thread: *mut c_void, n_priority: i32) -> i32;
}

/// 高精度定时器守卫：生效期间系统定时器精度为 1ms，Drop 时恢复。
pub struct HighResTimerGuard {
    active: bool,
}

impl HighResTimerGuard {
    pub fn new() -> Self {
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self { active: ok }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

/// 把当前线程提升为最高优先级（音频播放/本机延迟监听等喂数据线程）。
pub fn set_current_thread_time_critical() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

/// 把当前线程提升为高优先级（UDP 收发等低延迟线程）。
pub fn set_current_thread_highest() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

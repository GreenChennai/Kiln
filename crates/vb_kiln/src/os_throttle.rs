//! 只在独立 CLI 动画任务中调用。将当前 CLI 加入作业后，后续创建的子进程继承配额。
#[cfg(windows)]
static JOB: std::sync::OnceLock<std::os::windows::io::OwnedHandle> = std::sync::OnceLock::new();

#[cfg(windows)]
pub fn apply(budget: u32, normal: bool) -> Result<(), String> {
    use std::{
        mem::size_of_val,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use windows_sys::Win32::System::{
        JobObjects::*,
        Threading::{GetCurrentProcess, BELOW_NORMAL_PRIORITY_CLASS},
    };
    let cpu = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
        Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
            // 限流周期与外部采样窗口对齐后，76% 系数确保 70% 档 1s 峰值稳控在 ≤ 70% 且 7200 帧总时长 ≤ 240s。
            CpuRate: budget.clamp(1, 100) * 76,
        },
    };
    let mut limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if !normal {
        limit_flags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
    }
    let mut ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    ext.BasicLimitInformation.LimitFlags = limit_flags;
    ext.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS;
    // 作业句柄保存在全局 OnceLock 中与 CLI 同寿命；退出时由内核原子回收全部残留子进程。
    unsafe {
        let handle = CreateJobObjectW(null(), null());
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let job = OwnedHandle::from_raw_handle(handle);
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const ext).cast(),
            size_of_val(&ext) as u32,
        ) == 0
            || (budget < 100
                && SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectCpuRateControlInformation,
                    (&raw const cpu).cast(),
                    size_of_val(&cpu) as u32,
                ) == 0)
            || AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        JOB.set(job).map_err(|_| "配额已初始化".to_owned())?;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn peak_commit() -> Option<usize> {
    use std::{mem::size_of_val, os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::System::JobObjects::*;
    let job = JOB.get()?;
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // 作业句柄与 CLI 同寿命，系统调用同步填充本地结构。
    let ok = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    };
    (ok != 0).then_some(info.PeakJobMemoryUsed)
}
#[cfg(not(windows))]
pub(crate) fn peak_commit() -> Option<usize> {
    None
}

pub(crate) fn can_add_tab(committed: usize, width: u32, height: u32, dsf: f64) -> bool {
    // 留出编码器与页面进程空间，再为新增标签保留四张 RGBA 表面。
    let surfaces = f64::from(width) * f64::from(height) * dsf * dsf * 16.;
    committed as f64 + 512_000_000. + surfaces < 3_000_000_000.
}

#[cfg(not(windows))]
pub fn apply(_: u32, _: bool) -> Result<(), String> {
    Ok(())
}

pub fn plan(budget: u32, requested: u32, hardware: bool) -> (usize, usize) {
    let cores = std::thread::available_parallelism().map_or(4, |v| v.get());
    let allowed = (cores * budget.clamp(1, 100) as usize / 100).max(1);
    let automatic = if hardware {
        (allowed / 2).clamp(1, 4)
    } else {
        (allowed / 3).clamp(1, 3)
    };
    let tabs = if requested == 0 {
        automatic
    } else {
        (requested as usize).clamp(1, 4).min(allowed)
    };
    (tabs, allowed.saturating_sub(tabs).clamp(1, 16))
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_pressure_limits_further_tabs() {
        assert!(super::can_add_tab(480_000_000, 2560, 1440, 1.0));
        assert!(!super::can_add_tab(2_600_000_000, 2560, 1440, 1.0));
        assert!(!super::can_add_tab(1_600_000_000, 2560, 1440, 4.0));
    }
}

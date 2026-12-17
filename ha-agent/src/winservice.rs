//! Windows 原生服务控制：StartServiceCtrlDispatcherW + ServiceMain。
//! 仅当进程由 SCM 启动时进入服务模式；交互式 `ha-agent serve` 会收到 1063 并回落前台模式。

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
#[cfg(windows)]
use std::sync::{Arc, OnceLock};

#[cfg(windows)]
use tokio::sync::Notify;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::ERROR_FAILED_SERVICE_CONTROLLER_CONNECT;
#[cfg(windows)]
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};

#[cfg(windows)]
static SERVICE_PORT: AtomicU32 = AtomicU32::new(18630);
#[cfg(windows)]
static DATA_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
#[cfg(windows)]
static STOP_NOTIFY: OnceLock<Arc<Notify>> = OnceLock::new();
#[cfg(windows)]
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static IN_SERVICE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
pub fn running_as_service() -> bool {
    IN_SERVICE.load(Ordering::SeqCst)
}
#[cfg(windows)]
static CURRENT_STATE: AtomicU32 = AtomicU32::new(0);

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe fn report_state(state: SERVICE_STATUS_CURRENT_STATE, controls: u32, exit_code: u32, checkpoint: u32, wait_hint: u32) {
    CURRENT_STATE.store(state.0, Ordering::SeqCst);
    let h = STATUS_HANDLE.load(Ordering::SeqCst) as *mut core::ffi::c_void;
    if h.is_null() { return; }
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint,
    };
    let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(h), &st);
}

#[cfg(windows)]
unsafe extern "system" fn ctrl_handler(dwcontrol: u32, _event_type: u32, _event_data: *mut core::ffi::c_void, _context: *mut core::ffi::c_void) -> u32 {
    match dwcontrol {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_state(SERVICE_STOP_PENDING, 0, 0, 1, 5000);
            if let Some(n) = STOP_NOTIFY.get() { n.notify_one(); }
            0
        }
        SERVICE_CONTROL_INTERROGATE => {
            let cur = CURRENT_STATE.load(Ordering::SeqCst);
            report_state(
                SERVICE_STATUS_CURRENT_STATE(cur),
                if cur == SERVICE_RUNNING.0 { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
                0, 0, 0);
            0
        }
        _ => 0,
    }
}

#[cfg(windows)]
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows::core::PWSTR) {
    IN_SERVICE.store(true, Ordering::SeqCst);
    let name = wide("MssqlHAAgent");
    let handle = match RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(ctrl_handler), None) {
        Ok(h) => h,
        Err(_) => return,
    };
    STATUS_HANDLE.store(handle.0 as usize, Ordering::SeqCst);
    report_state(SERVICE_START_PENDING, 0, 0, 1, 3000);
    if let Err(e) = crate::acquire_single_instance_lock() {
        tracing::error!("Windows 服务启动失败：{}", e);
        report_state(SERVICE_STOPPED, 0, 1, 0, 0);
        return;
    }
    let port = SERVICE_PORT.load(Ordering::SeqCst) as u16;
    let data_dir = DATA_DIR.get().cloned().unwrap_or_else(|| std::path::PathBuf::from("."));
    let stop = Arc::new(Notify::new());
    let _ = STOP_NOTIFY.set(stop.clone());
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("Windows 服务创建 Tokio Runtime 失败：{}", e);
            report_state(SERVICE_STOPPED, 0, 1, 0, 0);
            return;
        }
    };
    report_state(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN, 0, 0, 0);
    let res = rt.block_on(crate::serve_inner(port, data_dir, Some(stop)));
    match res {
        Ok(()) => {
            tracing::info!("Windows 服务已停止");
            report_state(SERVICE_STOPPED, 0, 0, 0, 0);
        }
        Err(e) => {
            tracing::error!("Windows 服务异常退出：{}", e);
            report_state(SERVICE_STOPPED, 0, 1, 0, 0);
        }
    }
}

/// 尝试进入 Windows 服务模式。返回 Ok(true) 表示由 SCM 调用并已完成；
/// Ok(false) 表示当前是交互式启动（非服务），调用方走前台模式。
#[cfg(windows)]
pub fn try_run_as_service(port: u16, data_dir: std::path::PathBuf) -> Result<bool, String> {
    SERVICE_PORT.store(port as u32, Ordering::SeqCst);
    let _ = DATA_DIR.set(data_dir);
    let mut name = wide("MssqlHAAgent");
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: windows::core::PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: windows::core::PWSTR(std::ptr::null_mut()),
            lpServiceProc: None,
        },
    ];
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => Ok(true),
        Err(e) => {
            let low = e.code().0 as u32 & 0xFFFF;
            if low == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT.0 {
                Ok(false)
            } else {
                Err(format!("连接 Windows 服务控制管理器失败：{}", e))
            }
        }
    }
}

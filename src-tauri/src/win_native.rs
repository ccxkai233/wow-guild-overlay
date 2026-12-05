pub struct CapturedScreen {
    pub vx: i32,
    pub vy: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(windows)]
mod imp {
    use super::CapturedScreen;
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetSystemMetrics, IsWindow, SetForegroundWindow, SetWindowPos,
        HWND_TOPMOST, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SWP_SHOWWINDOW,
    };

    /// Windows 命名互斥量单实例锁，防止重复双击导致多个实例互相抢占全局热键
    pub fn acquire_single_instance_lock() -> bool {
        let name: Vec<u16> = "Local\\WowGuildOverlaySingleInstance\0"
            .encode_utf16()
            .collect();
        unsafe {
            match CreateMutexW(None, false, PCWSTR(name.as_ptr())) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        let _ = CloseHandle(handle);
                        return false;
                    }
                    // 保持互斥量句柄在进程生命周期内有效，退出时由系统自动回收
                    let _ = handle;
                    true
                }
                Err(_) => true,
            }
        }
    }

    pub fn get_foreground_hwnd() -> isize {
        unsafe { GetForegroundWindow().0 as isize }
    }

    pub fn restore_foreground_hwnd(raw: isize) {
        if raw == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw as *mut c_void);
            if IsWindow(hwnd).as_bool() {
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    pub fn place_topmost_physical(raw_hwnd: isize, x: i32, y: i32, w: i32, h: i32) {
        if raw_hwnd == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW);
        }
    }

    /// 截取整个 Windows 虚拟桌面（原生支持多显示器与混合 DPI 物理像素）
    pub fn capture_virtual_screen() -> Result<CapturedScreen, String> {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if vw <= 0 || vh <= 0 {
                return Err("无法读取虚拟桌面尺寸".to_string());
            }

            let hdc_screen = GetDC(HWND::default());
            if hdc_screen.is_invalid() {
                return Err("获取屏幕设备上下文失败".to_string());
            }

            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_invalid() {
                let _ = ReleaseDC(HWND::default(), hdc_screen);
                return Err("创建兼容内存 DC 失败".to_string());
            }

            let hbitmap = CreateCompatibleBitmap(hdc_screen, vw, vh);
            if hbitmap.is_invalid() {
                let _ = DeleteDC(hdc_mem);
                let _ = ReleaseDC(HWND::default(), hdc_screen);
                return Err("创建截屏位图失败".to_string());
            }

            let old_obj = SelectObject(hdc_mem, HGDIOBJ(hbitmap.0));
            let blit_res = BitBlt(hdc_mem, 0, 0, vw, vh, hdc_screen, vx, vy, SRCCOPY);

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: vw,
                    biHeight: -vh, // 负值表示自上而下扫描行
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: Default::default(),
            };

            let mut buf = vec![0u8; (vw as usize) * (vh as usize) * 4];
            let lines = if blit_res.is_ok() {
                GetDIBits(
                    hdc_mem,
                    hbitmap,
                    0,
                    vh as u32,
                    Some(buf.as_mut_ptr() as *mut c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };

            let _ = SelectObject(hdc_mem, old_obj);
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            let _ = DeleteDC(hdc_mem);
            let _ = ReleaseDC(HWND::default(), hdc_screen);

            if let Err(e) = blit_res {
                return Err(format!("屏幕抓取 BitBlt 失败: {e}"));
            }
            if lines == 0 {
                return Err("读取截屏像素数据失败".to_string());
            }

            // BGRA -> RGBA，Alpha 固定 255 防止透明像素失真
            for px in buf.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }

            Ok(CapturedScreen {
                vx,
                vy,
                width: vw as u32,
                height: vh as u32,
                rgba: buf,
            })
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::CapturedScreen;

    pub fn acquire_single_instance_lock() -> bool {
        true
    }
    pub fn get_foreground_hwnd() -> isize {
        0
    }
    pub fn restore_foreground_hwnd(_raw: isize) {}
    pub fn place_topmost_physical(_raw_hwnd: isize, _x: i32, _y: i32, _w: i32, _h: i32) {}
    pub fn capture_virtual_screen() -> Result<CapturedScreen, String> {
        Err("当前平台非 Windows，无法执行 Win32 截屏".to_string())
    }
}

pub use imp::{
    acquire_single_instance_lock, capture_virtual_screen, get_foreground_hwnd,
    place_topmost_physical, restore_foreground_hwnd,
};

// A minimal windowed program used only to exercise the close/restore path.
// Kept as plain FFI so it builds with rustc alone and adds no dependencies.
#![windows_subsystem = "windows"]

type Hwnd = *mut core::ffi::c_void;
type Hinstance = *mut core::ffi::c_void;

#[link(name = "user32")]
extern "system" {
    fn CreateWindowExW(
        dwexstyle: u32, lpclassname: *const u16, lpwindowname: *const u16,
        dwstyle: u32, x: i32, y: i32, w: i32, h: i32,
        hwndparent: Hwnd, hmenu: Hwnd, hinstance: Hinstance, lpparam: *const core::ffi::c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize;
    fn RegisterClassW(wc: *const WndClassW) -> u16;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
}

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfnwndproc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
    cbclsextra: i32,
    cbwndextra: i32,
    hinstance: Hinstance,
    hicon: Hwnd,
    hcursor: Hwnd,
    hbrbackground: Hwnd,
    lpszmenuname: *const u16,
    lpszclassname: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

unsafe extern "system" fn proc_(h: Hwnd, m: u32, w: usize, l: isize) -> isize {
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    let class = wide("GamingSessionTestApp");
    let title = wide("Gaming Session Test App");
    unsafe {
        let wc = WndClassW {
            style: 0,
            lpfnwndproc: Some(proc_),
            cbclsextra: 0,
            cbwndextra: 0,
            hinstance: core::ptr::null_mut(),
            hicon: core::ptr::null_mut(),
            hcursor: core::ptr::null_mut(),
            hbrbackground: core::ptr::null_mut(),
            lpszmenuname: core::ptr::null(),
            lpszclassname: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            0, class.as_ptr(), title.as_ptr(), 0x10CF0000,
            200, 200, 420, 220,
            core::ptr::null_mut(), core::ptr::null_mut(), core::ptr::null_mut(), core::ptr::null(),
        );
        if h.is_null() {
            std::process::exit(2);
        }
        ShowWindow(h, 1);
        let mut msg = Msg { hwnd: core::ptr::null_mut(), message: 0, wparam: 0, lparam: 0, time: 0, pt_x: 0, pt_y: 0 };
        while GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

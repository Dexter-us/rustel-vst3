//! Plugin-owned editors. All calls, window messages, and final releases run
//! on the same plugin thread that created the controller, never the callback.
#[cfg(not(windows))]
use vst3::{ComPtr, Steinberg::Vst::IEditController};

#[cfg(not(windows))]
pub(crate) fn register(_controller: ComPtr<IEditController>) -> u64 {
    0
}
#[cfg(not(windows))]
pub(crate) fn unregister(_id: u64) {}
#[cfg(not(windows))]
pub(crate) fn open(_id: u64, _title: &str) -> Result<(), String> {
    Err("Hosted instrument/effect editor windows are currently supported on Windows only.".into())
}
#[cfg(not(windows))]
pub(crate) fn close(_id: u64) {}
#[cfg(not(windows))]
pub(crate) fn dispose(_id: u64) {}
#[cfg(not(windows))]
pub(crate) fn pump() {}

#[cfg(windows)]
pub(crate) use windows::{close, dispose, open, pump, register, unregister};

#[cfg(windows)]
mod windows {
    use std::{
        cell::RefCell,
        collections::HashMap,
        ffi::c_void,
        ptr::{null, null_mut},
        sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
    };
    use vst3::{
        Class, ComPtr, ComWrapper,
        Steinberg::{Vst::*, *},
    };
    use windows_sys::Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleHandleExW,
        },
        UI::WindowsAndMessaging::*,
    };

    thread_local! {
        static EDITORS: RefCell<HashMap<u64, Editor>> = RefCell::new(HashMap::new());
    }
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    const STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;

    struct Editor {
        window: Option<Window>,
        controller: ComPtr<IEditController>,
    }

    pub(crate) fn register(controller: ComPtr<IEditController>) -> u64 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        EDITORS.with_borrow_mut(|editors| {
            editors.insert(
                id,
                Editor {
                    controller,
                    window: None,
                },
            );
        });
        id
    }

    pub(crate) fn unregister(id: u64) {
        // Drop outside the registry borrow: removed()/release() are plugin
        // calls and may dispatch messages of their own.
        let editor = EDITORS.with_borrow_mut(|editors| editors.remove(&id));
        drop(editor);
    }

    pub(crate) fn open(id: u64, title: &str) -> Result<(), String> {
        let controller = EDITORS.with_borrow(|editors| -> Result<_, String> {
            let editor = editors
                .get(&id)
                .ok_or("This plugin instance has ended. Evaluate the Patch again.")?;
            if let Some(window) = &editor.window {
                window.show();
                return Ok(None);
            }
            Ok(Some(editor.controller.clone()))
        })?;
        if let Some(controller) = controller {
            let window = Window::new(&controller, id, title)?;
            EDITORS.with_borrow_mut(|editors| {
                if let Some(editor) = editors.get_mut(&id) {
                    editor.window = Some(window);
                }
            });
        }
        Ok(())
    }

    pub(crate) fn close(id: u64) {
        // Keep the view attached while hidden so repeated open/close never
        // replaces the processor or resets the plugin's settings.
        EDITORS.with_borrow(|editors| {
            if let Some(window) = editors.get(&id).and_then(|editor| editor.window.as_ref()) {
                unsafe {
                    ShowWindow(window.hwnd, SW_HIDE);
                }
            }
        });
    }

    pub(crate) fn dispose(id: u64) {
        let window = EDITORS.with_borrow_mut(|editors| {
            editors.get_mut(&id).and_then(|editor| editor.window.take())
        });
        drop(window);
    }

    pub(crate) fn pump() {
        unsafe {
            let mut message: MSG = std::mem::zeroed();
            // Bound each turn so GUI traffic cannot starve plugin jobs.
            for _ in 0..128 {
                if PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_CLOSE {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }

    fn dimensions(rect: &ViewRect) -> Result<(i32, i32), String> {
        let width = rect.right.checked_sub(rect.left).unwrap_or(0);
        let height = rect.bottom.checked_sub(rect.top).unwrap_or(0);
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return Err("The plugin reported an invalid editor size.".into());
        }
        Ok((width, height))
    }

    fn outer_size(width: i32, height: i32) -> (i32, i32) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        unsafe {
            AdjustWindowRectEx(&mut rect, STYLE, 0, 0);
        }
        (rect.right - rect.left, rect.bottom - rect.top)
    }

    struct Frame {
        hwnd: AtomicPtr<c_void>,
        resizing: AtomicBool,
        view: usize,
    }
    impl Class for Frame {
        type Interfaces = (IPlugFrame,);
    }
    impl IPlugFrameTrait for Frame {
        unsafe fn resizeView(&self, view: *mut IPlugView, rect: *mut ViewRect) -> tresult {
            if view.is_null() || rect.is_null() || view as usize != self.view {
                return kInvalidArgument;
            }
            let hwnd = self.hwnd.load(Ordering::Acquire);
            if hwnd.is_null() || self.resizing.swap(true, Ordering::AcqRel) {
                return kResultFalse;
            }
            let result = (|| {
                let (width, height) = dimensions(unsafe { &*rect }).map_err(|_| ())?;
                let (width, height) = outer_size(width, height);
                if unsafe {
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        0,
                        0,
                        width,
                        height,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                } == 0
                {
                    return Err(());
                }
                unsafe {
                    ((*(*view).vtbl).onSize)(view, rect);
                }
                Ok(())
            })();
            self.resizing.store(false, Ordering::Release);
            if result.is_ok() {
                kResultOk
            } else {
                kResultFalse
            }
        }
    }

    struct Window {
        hwnd: HWND,
        instance: HINSTANCE,
        class_name: Vec<u16>,
        view: ComPtr<IPlugView>,
        frame: ComWrapper<Frame>,
        attached: bool,
    }
    impl Window {
        fn new(controller: &ComPtr<IEditController>, id: u64, title: &str) -> Result<Self, String> {
            let view = unsafe { ComPtr::from_raw(controller.createView(c"editor".as_ptr())) }
                .ok_or("This VST3 does not provide its own editor window.")?;
            Self::with_view(view, id, title)
        }

        fn with_view(view: ComPtr<IPlugView>, id: u64, title: &str) -> Result<Self, String> {
            if unsafe { view.isPlatformTypeSupported(c"HWND".as_ptr()) } != kResultOk {
                return Err("This plugin does not support a Windows editor window.".into());
            }
            let mut rect = ViewRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { view.getSize(&mut rect) } != kResultOk {
                return Err("The plugin could not report its editor size.".into());
            }
            let (width, height) = dimensions(&rect)?;
            let (width, height) = outer_size(width, height);
            let class_name = format!("RustelHostedVstEditor-{id}\0")
                .encode_utf16()
                .collect::<Vec<_>>();
            let title = format!("Rustel · {title}\0")
                .encode_utf16()
                .collect::<Vec<_>>();
            let mut instance = null_mut();
            // Use this DLL's module, not the DAW's executable. Unregister
            // the class before unloading the DLL so no stale WNDPROC remains.
            if unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                        | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    window_proc as *const () as *const u16,
                    &mut instance,
                )
            } == 0
            {
                return Err("Could not locate Rustel's window module.".into());
            }
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class_name.as_ptr(),
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                ..unsafe { std::mem::zeroed() }
            };
            if unsafe { RegisterClassW(&class) } == 0 {
                return Err("Could not register the VST editor window.".into());
            }
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    STYLE,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    width,
                    height,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                )
            };
            if hwnd.is_null() {
                unsafe {
                    UnregisterClassW(class_name.as_ptr(), instance);
                }
                return Err("Windows could not create the VST editor window.".into());
            }
            let frame = ComWrapper::new(Frame {
                hwnd: AtomicPtr::new(hwnd),
                resizing: AtomicBool::new(false),
                view: view.as_ptr() as usize,
            });
            let mut window = Self {
                hwnd,
                instance,
                class_name,
                view,
                frame,
                attached: false,
            };
            unsafe {
                window.view.setFrame(crate::com::pointer(&window.frame));
            }
            if unsafe { window.view.attached(hwnd, c"HWND".as_ptr()) } != kResultOk {
                return Err("The plugin could not attach its editor to the window.".into());
            }
            window.attached = true;
            unsafe {
                window.view.onSize(&mut rect);
            }
            window.show();
            Ok(window)
        }

        fn show(&self) {
            unsafe {
                ShowWindow(self.hwnd, SW_RESTORE);
                SetForegroundWindow(self.hwnd);
                self.view.onFocus(1);
            }
        }
    }
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                self.view.onFocus(0);
                if self.attached {
                    self.view.removed();
                }
                self.view.setFrame(null_mut());
                self.frame.hwnd.store(null_mut(), Ordering::Release);
                DestroyWindow(self.hwnd);
                UnregisterClassW(self.class_name.as_ptr(), self.instance);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{Arc, atomic::AtomicU32};

        struct TestView {
            attached: Arc<AtomicU32>,
            removed: Arc<AtomicU32>,
        }
        impl Class for TestView {
            type Interfaces = (IPlugView,);
        }
        impl IPlugViewTrait for TestView {
            unsafe fn isPlatformTypeSupported(&self, _platform: FIDString) -> tresult {
                kResultOk
            }
            unsafe fn attached(&self, parent: *mut c_void, _platform: FIDString) -> tresult {
                assert!(!parent.is_null());
                self.attached.fetch_add(1, Ordering::Relaxed);
                kResultOk
            }
            unsafe fn removed(&self) -> tresult {
                self.removed.fetch_add(1, Ordering::Relaxed);
                kResultOk
            }
            unsafe fn onWheel(&self, _distance: f32) -> tresult {
                kResultOk
            }
            unsafe fn onKeyDown(&self, _key: char16, _code: int16, _mods: int16) -> tresult {
                kResultFalse
            }
            unsafe fn onKeyUp(&self, _key: char16, _code: int16, _mods: int16) -> tresult {
                kResultFalse
            }
            unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
                unsafe {
                    *size = ViewRect {
                        left: 0,
                        top: 0,
                        right: 440,
                        bottom: 240,
                    };
                }
                kResultOk
            }
            unsafe fn onSize(&self, _size: *mut ViewRect) -> tresult {
                kResultOk
            }
            unsafe fn onFocus(&self, _state: TBool) -> tresult {
                kResultOk
            }
            unsafe fn setFrame(&self, _frame: *mut IPlugFrame) -> tresult {
                kResultOk
            }
            unsafe fn canResize(&self) -> tresult {
                kResultFalse
            }
            unsafe fn checkSizeConstraint(&self, _rect: *mut ViewRect) -> tresult {
                kResultOk
            }
        }

        #[test]
        fn editor_window_hides_reopens_and_releases_view() {
            let attached = Arc::new(AtomicU32::new(0));
            let removed = Arc::new(AtomicU32::new(0));
            let view = ComWrapper::new(TestView {
                attached: attached.clone(),
                removed: removed.clone(),
            })
            .to_com_ptr::<IPlugView>()
            .unwrap();
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let window = Window::with_view(view, id, "Editor lifecycle test").unwrap();
            let hwnd = window.hwnd;
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                GetClientRect(hwnd, &mut client);
                assert_eq!((client.right, client.bottom), (440, 240));
                SendMessageW(hwnd, WM_CLOSE, 0, 0);
                assert_eq!(IsWindowVisible(hwnd), 0);
            }
            window.show();
            assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
            assert_eq!(attached.load(Ordering::Relaxed), 1);
            assert_eq!(removed.load(Ordering::Relaxed), 0);
            let mut size = ViewRect {
                left: 0,
                top: 0,
                right: 600,
                bottom: 320,
            };
            let frame = window.frame.as_com_ref::<IPlugFrame>().unwrap();
            assert_eq!(
                unsafe { frame.resizeView(window.view.as_ptr(), &mut size) },
                kResultOk
            );
            unsafe {
                GetClientRect(hwnd, &mut client);
            }
            assert_eq!((client.right, client.bottom), (600, 320));
            drop(window);
            assert_eq!(removed.load(Ordering::Relaxed), 1);
            assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        }

        #[test]
        fn editor_invalid_dimensions_are_refused() {
            assert!(
                dimensions(&ViewRect {
                    left: 0,
                    top: 0,
                    right: -1,
                    bottom: 200
                })
                .is_err()
            );
            assert!(
                dimensions(&ViewRect {
                    left: i32::MIN,
                    top: 0,
                    right: i32::MAX,
                    bottom: 200
                })
                .is_err()
            );
        }
    }
}

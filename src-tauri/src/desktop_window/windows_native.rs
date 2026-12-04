#![allow(unsafe_code)]
//! Small WebView2 COM boundary. Tauri does not expose ProcessFailed or native
//! accelerator events as cross-platform events, so unsafe registration stays here.

use webview2_com::{
    AcceleratorKeyPressedEventHandler, ContainsFullScreenElementChangedEventHandler,
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
        COREWEBVIEW2_PHYSICAL_KEY_STATUS, COREWEBVIEW2_PROCESS_FAILED_KIND,
        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
        COREWEBVIEW2_PROCESS_FAILED_REASON, ICoreWebView2ProcessFailedEventArgs2,
    },
    ProcessFailedEventHandler,
};
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    },
    core::Interface,
};

use super::{
    DesktopKey, DesktopShortcut, DesktopShortcut::Zoom, DesktopWindowState, RendererFailureAction,
    ShortcutModifiers, UiZoom, desktop_shortcut, recover_renderer,
};
use tauri::{Manager, Runtime, Webview, WebviewWindow};

fn key_is_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: GetKeyState accepts every virtual-key value and has no pointers or
    // lifetime requirements. Shortcuts run on WebView2's UI thread.
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

fn windows_shortcut_key(
    key: u32,
    physical: &COREWEBVIEW2_PHYSICAL_KEY_STATUS,
) -> Option<DesktopKey> {
    match key {
        0x52 => Some(DesktopKey::R),
        0xbb => Some(DesktopKey::Equal),
        0x6b => Some(DesktopKey::NumpadAdd),
        0xbd => Some(DesktopKey::Minus),
        0x6d => Some(DesktopKey::NumpadSubtract),
        0x30 => Some(DesktopKey::Digit0),
        0x60 => Some(DesktopKey::Numpad0),
        // NumLock-off Numpad0 arrives as VK_INSERT. Only the unextended
        // keypad scan code 0x52 maps to Numpad0; the separate Insert key must not.
        0x2d if physical.ScanCode == 0x52 && !physical.IsExtendedKey.as_bool() => {
            Some(DesktopKey::Numpad0)
        }
        _ => None,
    }
}

pub fn restore_zoom<R: Runtime>(window: &Webview<R>, factor: f64) {
    if let Err(error) = window.with_webview(move |webview| {
        // SAFETY: Tauri owns this controller and SetZoomFactor takes only a
        // finite value validated by UiZoom, with no raw pointers.
        if let Err(error) = unsafe { webview.controller().SetZoomFactor(factor) } {
            tracing::warn!(
                target = "coterm::desktop",
                %error,
                "Unable to restore WebView2 zoom"
            );
        }
    }) {
        tracing::warn!(
            target = "coterm::desktop",
            %error,
            "Unable to access WebView2 for zoom restoration"
        );
    }
}

pub fn install<R: Runtime>(window: &WebviewWindow<R>) {
    let app = window.app_handle().clone();
    let state = window.state::<DesktopWindowState>().inner().clone();
    let zoom = window.state::<UiZoom>().inner().clone();
    let saved_factor = zoom.factor();
    let label = window.label().to_owned();
    let shortcut_app = app.clone();
    let shortcut_label = label.clone();
    if let Err(error) = window.with_webview(move |webview| {
        // SAFETY: Tauri owns the controller for the lifetime of this WebView;
        // CoreWebView2 only obtains its COM interface without creating a second owner.
        let core = match unsafe { webview.controller().CoreWebView2() } {
            Ok(core) => core,
            Err(error) => {
                tracing::error!(
                    target = "coterm::desktop",
                    %error,
                    "Unable to access WebView2 for renderer recovery"
                );
                return;
            }
        };
        // SAFETY: SetZoomFactor has no pointers and receives UiZoom's bounded,
        // finite factor. This applies restored state at initial window creation.
        if let Err(error) = unsafe { webview.controller().SetZoomFactor(saved_factor) } {
            tracing::warn!(
                target = "coterm::desktop",
                %error,
                "Unable to initialize WebView2 zoom"
            );
        }

        let shortcut_handler =
            AcceleratorKeyPressedEventHandler::create(Box::new(move |sender, args| {
                let (Some(controller), Some(args)) = (sender, args) else {
                    return Ok(());
                };
                let mut kind = Default::default();
                // SAFETY: args is WebView2's live event object and kind is a valid
                // out pointer used only during this callback.
                unsafe { args.KeyEventKind(&mut kind) }?;
                let key_kind = kind.0;
                if key_kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN.0
                    && key_kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN.0
                {
                    return Ok(());
                }
                let mut virtual_key = 0_u32;
                // SAFETY: virtual_key is a valid out pointer owned by this stack frame.
                unsafe { args.VirtualKey(&mut virtual_key) }?;
                let mut physical = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                // SAFETY: physical is a valid out pointer; failure is non-fatal
                // because GetKeyState still supplies the Alt state below.
                let _ = unsafe { args.PhysicalKeyStatus(&mut physical) };
                let Some(key) = windows_shortcut_key(virtual_key, &physical) else {
                    return Ok(());
                };
                let modifiers = ShortcutModifiers {
                    control: key_is_down(VK_CONTROL),
                    shift: key_is_down(VK_SHIFT),
                    alt: key_is_down(VK_MENU) || physical.IsMenuKeyDown.as_bool(),
                    meta: key_is_down(VK_LWIN) || key_is_down(VK_RWIN),
                };
                let Some(shortcut) = desktop_shortcut(key, modifiers) else {
                    return Ok(());
                };
                match shortcut {
                    DesktopShortcut::Reload => {
                        if let Some(window) = shortcut_app.get_webview_window(&shortcut_label) {
                            window
                                .state::<DesktopWindowState>()
                                .reset_renderer_observation(&shortcut_label);
                            if let Err(error) = window.reload() {
                                tracing::error!(
                                    target = "coterm::desktop",
                                    %error,
                                    "Manual renderer reload failed"
                                );
                            }
                        }
                    }
                    Zoom(action) => {
                        let factor = zoom.apply(action);
                        // SAFETY: controller is supplied by this live event and
                        // factor remains finite and in the supported range.
                        unsafe { controller.SetZoomFactor(factor) }?;
                    }
                }
                // SAFETY: args is live and SetHandled takes an ordinary boolean.
                // Handled keys are not also delivered to renderer terminal input.
                unsafe { args.SetHandled(true) }?;
                Ok(())
            }));
        let mut shortcut_token = 0_i64;
        // SAFETY: WebView2 retains the handler and writes one registration token
        // to a valid stack out pointer; both remain associated with this controller.
        if let Err(error) = unsafe {
            webview
                .controller()
                .add_AcceleratorKeyPressed(&shortcut_handler, &mut shortcut_token)
        } {
            tracing::error!(
                target = "coterm::desktop",
                %error,
                "Unable to register WebView2 desktop shortcuts"
            );
        }

        let fullscreen_state = state.clone();
        let fullscreen_label = label.clone();
        let fullscreen_handler =
            ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
                let Some(core) = sender else {
                    return Ok(());
                };
                let mut contains = Default::default();
                // SAFETY: sender is this WebView's live source object and the
                // boolean out pointer remains valid for the duration of the call.
                unsafe { core.ContainsFullScreenElement(&mut contains) }?;
                fullscreen_state.set_html_fullscreen(&fullscreen_label, contains.as_bool());
                Ok(())
            }));
        let mut fullscreen_token = 0_i64;
        // SAFETY: the live CoreWebView2 retains this fixed handler and writes a
        // single registration token to a valid stack out pointer.
        if let Err(error) = unsafe {
            core.add_ContainsFullScreenElementChanged(&fullscreen_handler, &mut fullscreen_token)
        } {
            tracing::error!(
                target = "coterm::desktop",
                %error,
                "Unable to register WebView2 HTML fullscreen logging"
            );
        }

        let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            // SAFETY: args is the live object supplied by ProcessFailed and kind is
            // a valid out pointer used only for the duration of this callback.
            unsafe { args.ProcessFailedKind(&mut kind) }?;
            let action = match kind {
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                | COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
                    RendererFailureAction::Reload
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                    RendererFailureAction::Unresponsive
                }
                COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED => RendererFailureAction::Gpu,
                _ => RendererFailureAction::Ignore,
            };
            let mut reason = format!("{kind:?}");
            let mut exit_code = None;
            if let Ok(details) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                // SAFETY: details is the same event args object cast to its extended
                // interface; these pinned bindings require valid COM out pointers.
                let mut value = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
                if unsafe { details.Reason(&mut value) }.is_ok() {
                    reason = format!("{value:?}");
                }
                let mut code = 0_i32;
                if unsafe { details.ExitCode(&mut code) }.is_ok() {
                    exit_code = Some(code);
                }
            }
            recover_renderer(&app, &state, &label, &reason, exit_code, action);
            Ok(())
        }));
        let mut token = 0_i64;
        // SAFETY: handler remains owned by WebView2 until its matching event token is
        // destroyed; token is a valid out pointer. WebView2 retains the registration.
        if let Err(error) = unsafe { core.add_ProcessFailed(&handler, &mut token) } {
            tracing::error!(
                target = "coterm::desktop",
                %error,
                "Unable to register WebView2 renderer recovery"
            );
        }
    }) {
        tracing::error!(
            target = "coterm::desktop",
            %error,
            "Unable to attach native WebView2 recovery"
        );
    }
}

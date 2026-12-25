#![allow(improper_ctypes_definitions)]
use crate::macos::common::*;
use crate::rdev::{Event, GrabError};
use cocoa::base::nil;
use cocoa::foundation::NSAutoreleasePool;
use core_foundation::base::CFRelease;
use core_graphics::{
    event::{CGEventFlags, CGEventTapLocation, CGEventType},
    event_source::CGEventSourceStateID,
};
use std::{cell::Cell, os::raw::c_void};

extern "C" {
    // core-foundation-sys 0.8.3 does not expose this function.
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CGEventSourceFlagsState(state: CGEventSourceStateID) -> CGEventFlags;
}

static mut GLOBAL_CALLBACK: Option<Box<dyn FnMut(Event) -> Option<Event>>> = None;

unsafe fn current_modifier_flags() -> CGEventFlags {
    // The session can miss an Fn press swallowed by grab(). HID sees it before
    // filtering, but can miss modifiers posted directly to the session.
    let state = CGEventSourceStateID::HIDSystemState;
    normalize_modifier_flags(
        CGEventSourceFlagsState(state),
        CGEventSourceKeyState(state, crate::kVK_Function),
    )
}

fn normalize_modifier_flags(snapshot: CGEventFlags, fn_down: bool) -> CGEventFlags {
    let mut flags = snapshot;
    // Quartz can retain key identifiers from the last event, including Fn for F1-F19.
    // Preserve unnamed bits because convert() compares the entire flag value.
    flags.remove(CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagHelp);
    if !fn_down {
        flags.remove(CGEventFlags::CGEventFlagSecondaryFn);
    }
    flags
}

unsafe extern "C" fn raw_callback(
    _proxy: CGEventTapProxy,
    _type: CGEventType,
    cg_event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if let CGEventType::TapDisabledByTimeout = _type {
        // SAFETY: grab() fills this slot before starting the run loop and invalidates
        // the tap before the slot goes out of scope.
        let tap = *user_info.cast::<CFMachPortRef>();
        CGEventTapEnable(tap, true);
        // convert() treats flags < LAST_FLAGS as a release. If the tap missed Cmd up,
        // the lower Shift flag would make the next Shift press look like a release.
        // Clearing LAST_FLAGS would misread Cmd up as a press if Cmd was still held.
        // Refresh without waiting for listen() to release the keyboard lock.
        match KEYBOARD_STATE.try_lock() {
            Ok(_guard) => LAST_FLAGS = current_modifier_flags(),
            Err(err) => log::warn!("Cannot refresh macOS modifier flags after timeout: {err}"),
        }
        log::warn!("macOS event tap disabled by timeout; requested re-enable, pending key-up events may be lost");
        return cg_event;
    }

    // println!("Event ref {:?}", cg_event_ptr);
    // let cg_event: CGEvent = transmute_copy::<*mut c_void, CGEvent>(&cg_event_ptr);
    if let Ok(mut state) = KEYBOARD_STATE.lock() {
        if let Some(keyboard) = state.as_mut() {
            if let Some(event) = convert(_type, &cg_event, keyboard) {
                if let Some(callback) = &mut GLOBAL_CALLBACK {
                    if callback(event).is_none() {
                        cg_event.set_type(CGEventType::Null);
                    }
                }
            }
        }
    }
    cg_event
}

static mut CUR_LOOP: CFRunLoopSourceRef = std::ptr::null_mut();

#[inline]
pub fn is_grabbed() -> bool {
    unsafe {
        !CUR_LOOP.is_null()
    }
}

pub fn grab<T>(callback: T) -> Result<(), GrabError>
where
    T: FnMut(Event) -> Option<Event> + 'static,
{
    if is_grabbed() {
        return Ok(());
    }

    unsafe {
        GLOBAL_CALLBACK = Some(Box::new(callback));
        let _pool = NSAutoreleasePool::new(nil);
        // Quartz gives raw_callback a proxy, but CGEventTapEnable needs the tap itself.
        // Pass the cell's address as user_info and fill it when CGEventTapCreate returns.
        let tap_context = Cell::<CFMachPortRef>::new(std::ptr::null());
        let tap = CGEventTapCreate(
            CGEventTapLocation::Session, // HID, Session, AnnotatedSession,
            kCGHeadInsertEventTap,
            CGEventTapOption::Default,
            kCGEventMaskForAllEvents,
            raw_callback,
            tap_context.as_ptr().cast(),
        );
        if tap.is_null() {
            return Err(GrabError::EventTapError);
        }
        tap_context.set(tap);
        let _loop = CFMachPortCreateRunLoopSource(nil, tap, 0);
        if _loop.is_null() {
            // CFRelease alone can leave even an unscheduled tap registered.
            CFMachPortInvalidate(tap);
            CFRelease(tap);
            return Err(GrabError::LoopSourceError);
        }

        CUR_LOOP = CFRunLoopGetCurrent() as _;
        CFRunLoopAddSource(CUR_LOOP, _loop, kCFRunLoopCommonModes);

        CGEventTapEnable(tap, true);
        CFRunLoopRun();
        CFMachPortInvalidate(tap);
        CFRelease(_loop.cast());
        CFRelease(tap);
    }
    Ok(())
}

pub fn exit_grab() -> Result<(), GrabError> {
    unsafe {
        if !CUR_LOOP.is_null() {
            CFRunLoopStop(CUR_LOOP);
            CUR_LOOP = std::ptr::null_mut();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{kVK_Shift, EventType, Key};
    use core_graphics::event_source::CGEventSource;

    extern "C" {
        fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    }

    #[test]
    #[serial_test::serial]
    fn timeout_reenables_disabled_grab_tap() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let event = CGEventRef::new(source).unwrap();
        unsafe {
            // A mouse-only listener needs no keyboard access and never runs a loop.
            let tap = CGEventTapCreate(
                CGEventTapLocation::Session,
                kCGHeadInsertEventTap,
                CGEventTapOption::ListenOnly,
                1 << CGEventType::MouseMoved as u64,
                raw_callback,
                nil,
            );
            assert!(!tap.is_null(), "failed to create the test event tap");
            CGEventTapEnable(tap, false);
            assert!(!CGEventTapIsEnabled(tap));
            let transient = CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagHelp;
            let previous = {
                let _guard = KEYBOARD_STATE.lock().unwrap();
                let previous = LAST_FLAGS;
                LAST_FLAGS = transient;
                previous
            };
            let context = std::ptr::from_ref(&tap).cast_mut().cast();
            raw_callback(nil, CGEventType::TapDisabledByTimeout, event, context);
            let enabled = CGEventTapIsEnabled(tap);
            CFMachPortInvalidate(tap);
            CFRelease(tap);
            let guard = KEYBOARD_STATE.lock().unwrap();
            let refreshed = LAST_FLAGS;
            LAST_FLAGS = previous;
            drop(guard);
            assert!(enabled, "the event tap stayed disabled after a timeout");
            assert!(!refreshed.intersects(transient));
        }
    }

    #[test]
    #[serial_test::serial]
    fn shift_press_after_timeout_ignores_stale_fn() {
        const SYSTEM_EVENT_FLAG: u64 = 0x2000_0000;
        // SAFETY: CGEventFlags is a repr(C) u64 wrapper. Quartz includes this unnamed bit.
        let system: CGEventFlags = unsafe { std::mem::transmute(SYSTEM_EVENT_FLAG) };
        // F17 left Fn in the session snapshot, but the next Shift press has no Fn flag.
        let snapshot = system | CGEventFlags::CGEventFlagSecondaryFn;
        let normalized = normalize_modifier_flags(snapshot, false);
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let shift = CGEventRef::new_keyboard_event(source, kVK_Shift, true).unwrap();
        shift.set_flags(system | CGEventFlags::CGEventFlagShift);

        let mut state = KEYBOARD_STATE.lock().unwrap();
        let keyboard = state.as_mut().unwrap();
        let next = unsafe {
            let previous = LAST_FLAGS;
            LAST_FLAGS = normalized;
            let next = convert(CGEventType::FlagsChanged, &shift, keyboard);
            LAST_FLAGS = previous;
            next
        };
        drop(state);
        assert_eq!(
            next.unwrap().event_type,
            EventType::KeyPress(Key::ShiftLeft)
        );
        assert_eq!(normalized, system);
    }
}

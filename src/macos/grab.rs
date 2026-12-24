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
    let state = CGEventSourceStateID::CombinedSessionState;
    let mut flags = CGEventSourceFlagsState(state);
    // Quartz can retain key identifiers from the last event, including Fn for F1-F19.
    flags.remove(CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagHelp);
    if !CGEventSourceKeyState(state, crate::kVK_Function) {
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
        // Only the grab run loop calls us, and it invalidates the tap before returning.
        let tap = *user_info.cast::<CFMachPortRef>();
        CGEventTapEnable(tap, true);
        // A missed release can invert the next FlagsChanged event. Never wait on listen().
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
    fn timeout_reenables_disabled_grab_tap() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let event = CGEventRef::new_keyboard_event(source, kVK_Shift, true).unwrap();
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
            // Command was released while the tap was disabled.
            let previous = {
                let _guard = KEYBOARD_STATE.lock().unwrap();
                let previous = LAST_FLAGS;
                LAST_FLAGS = CGEventFlags::CGEventFlagCommand;
                previous
            };
            let context = std::ptr::from_ref(&tap).cast_mut().cast();
            let event = raw_callback(nil, CGEventType::TapDisabledByTimeout, event, context);
            let enabled = CGEventTapIsEnabled(tap);
            CFRelease(tap);
            let flags = CGEventSourceFlagsState(CGEventSourceStateID::CombinedSessionState);
            event.set_flags(flags | CGEventFlags::CGEventFlagShift);
            let mut state = KEYBOARD_STATE.lock().unwrap();
            let next = convert(CGEventType::FlagsChanged, &event, state.as_mut().unwrap());
            LAST_FLAGS = previous;
            drop(state);
            assert!(enabled, "the event tap stayed disabled after a timeout");
            assert_eq!(
                next.unwrap().event_type,
                EventType::KeyPress(Key::ShiftLeft)
            );
        }
    }
}

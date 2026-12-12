pub mod keyboard;
pub mod mouse;

// UInputHandle::write may return after only part of the event buffer.
fn write_events(
    handle: &input_linux::UInputHandle<std::fs::File>,
    events: &[input_linux::sys::input_event],
) -> std::io::Result<()> {
    use std::io::Write;
    // Callers construct zero-initialized input_event structs, including padding.
    let bytes = unsafe {
        std::slice::from_raw_parts(events.as_ptr().cast::<u8>(), std::mem::size_of_val(events))
    };
    handle.as_inner().write_all(bytes)
}

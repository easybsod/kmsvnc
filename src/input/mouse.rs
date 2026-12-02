use std::fs::OpenOptions;

use anyhow::{Context, Result};
use input_linux::{
    AbsoluteAxis, AbsoluteInfo, AbsoluteInfoSetup, EventKind, InputId, Key, RelativeAxis,
    UInputHandle,
};

/// Absolute-positioning virtual pointer backed by uinput.
///
/// RFB pointer events contain absolute framebuffer coordinates, so expose a
/// device that looks like a USB tablet rather than translating coordinates to
/// relative mouse deltas.  libinput treats this class of device as a pointer
/// and maps ABS_X/ABS_Y directly to the desktop.
pub struct VirtualMouse {
    handle: UInputHandle<std::fs::File>,
    last_button_mask: u8,
}

impl VirtualMouse {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .context("Cannot open /dev/uinput")?;

        let handle = UInputHandle::new(file);

        handle.set_evbit(EventKind::Key).context("set EV_KEY")?;
        handle
            .set_keybit(Key::ButtonLeft)
            .context("set BTN_LEFT")?;
        handle
            .set_keybit(Key::ButtonMiddle)
            .context("set BTN_MIDDLE")?;
        handle
            .set_keybit(Key::ButtonRight)
            .context("set BTN_RIGHT")?;

        handle
            .set_evbit(EventKind::Absolute)
            .context("set EV_ABS")?;
        handle
            .set_absbit(AbsoluteAxis::X)
            .context("set ABS_X")?;
        handle
            .set_absbit(AbsoluteAxis::Y)
            .context("set ABS_Y")?;

        // QEMU USB Tablet also exposes a wheel on the same absolute pointer.
        // This makes the uinput device behave like the physical/virtual tablet
        // devices that GNOME/libinput already handles well.
        handle
            .set_evbit(EventKind::Relative)
            .context("set EV_REL")?;
        handle
            .set_relbit(RelativeAxis::Wheel)
            .context("set REL_WHEEL")?;
        handle
            .set_relbit(RelativeAxis::HorizontalWheel)
            .context("set REL_HWHEEL")?;

        let id = InputId {
            bustype: 0x03, // BUS_USB; matches common absolute USB tablet devices
            vendor: 0x1234,
            product: 0x5680,
            version: 1,
        };

        let abs = [
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::X,
                info: AbsoluteInfo {
                    value: 0,
                    minimum: 0,
                    maximum: width.saturating_sub(1) as i32,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            },
            AbsoluteInfoSetup {
                axis: AbsoluteAxis::Y,
                info: AbsoluteInfo {
                    value: 0,
                    minimum: 0,
                    maximum: height.saturating_sub(1) as i32,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            },
        ];

        handle
            .create(&id, b"kmsvnc-pointer", 0, &abs)
            .context("create uinput pointer device")?;

        tracing::info!("Created virtual absolute pointer ({}x{})", width, height);
        std::thread::sleep(std::time::Duration::from_millis(100));

        Ok(Self {
            handle,
            last_button_mask: 0,
        })
    }

    /// Process a standard RFB PointerEvent.
    ///
    /// RFB button mask:
    /// bit 0 left, bit 1 middle, bit 2 right,
    /// bit 3 wheel up, bit 4 wheel down,
    /// bit 5 wheel left, bit 6 wheel right.
    pub fn handle_pointer(&mut self, button_mask: u8, x: u16, y: u16) -> Result<()> {
        let mut events = Vec::with_capacity(10);

        // Absolute motion is sent on every pointer event. This keeps the local
        // compositor cursor aligned with the VNC client's coordinates even if
        // the local mouse was moved in between remote events.
        events.push(make_event(EV_ABS, ABS_X, x as i32));
        events.push(make_event(EV_ABS, ABS_Y, y as i32));

        self.push_button_transition(&mut events, button_mask, 0, BTN_LEFT);
        self.push_button_transition(&mut events, button_mask, 1, BTN_MIDDLE);
        self.push_button_transition(&mut events, button_mask, 2, BTN_RIGHT);

        // Wheel buttons in RFB are momentary. Only emit on the rising edge so
        // a press+release sequence becomes one wheel step instead of two.
        if rising_edge(self.last_button_mask, button_mask, 3) {
            events.push(make_event(EV_REL, REL_WHEEL, 1));
        }
        if rising_edge(self.last_button_mask, button_mask, 4) {
            events.push(make_event(EV_REL, REL_WHEEL, -1));
        }
        if rising_edge(self.last_button_mask, button_mask, 5) {
            events.push(make_event(EV_REL, REL_HWHEEL, -1));
        }
        if rising_edge(self.last_button_mask, button_mask, 6) {
            events.push(make_event(EV_REL, REL_HWHEEL, 1));
        }

        events.push(make_event(EV_SYN, SYN_REPORT, 0));
        super::write_events(&self.handle, &events).context("write pointer events")?;
        self.last_button_mask = button_mask;
        Ok(())
    }

    fn push_button_transition(
        &self,
        events: &mut Vec<input_linux::sys::input_event>,
        button_mask: u8,
        bit: u8,
        code: u16,
    ) {
        let old = (self.last_button_mask >> bit) & 1;
        let new = (button_mask >> bit) & 1;
        if old != new {
            events.push(make_event(EV_KEY, code, new as i32));
        }
    }
}

impl Drop for VirtualMouse {
    fn drop(&mut self) {
        if let Err(e) = self.handle.dev_destroy() {
            tracing::warn!("Failed to destroy pointer device: {e}");
        }
    }
}

fn rising_edge(old_mask: u8, new_mask: u8, bit: u8) -> bool {
    (old_mask & (1 << bit)) == 0 && (new_mask & (1 << bit)) != 0
}

const EV_SYN: u16 = input_linux::sys::EV_SYN as u16;
const EV_KEY: u16 = input_linux::sys::EV_KEY as u16;
const EV_REL: u16 = input_linux::sys::EV_REL as u16;
const EV_ABS: u16 = input_linux::sys::EV_ABS as u16;
const SYN_REPORT: u16 = input_linux::sys::SYN_REPORT as u16;
const BTN_LEFT: u16 = input_linux::sys::BTN_LEFT as u16;
const BTN_MIDDLE: u16 = input_linux::sys::BTN_MIDDLE as u16;
const BTN_RIGHT: u16 = input_linux::sys::BTN_RIGHT as u16;
const REL_HWHEEL: u16 = input_linux::sys::REL_HWHEEL as u16;
const REL_WHEEL: u16 = input_linux::sys::REL_WHEEL as u16;
const ABS_X: u16 = input_linux::sys::ABS_X as u16;
const ABS_Y: u16 = input_linux::sys::ABS_Y as u16;

fn make_event(type_: u16, code: u16, value: i32) -> input_linux::sys::input_event {
    let mut ev: input_linux::sys::input_event = unsafe { std::mem::zeroed() };
    ev.type_ = type_;
    ev.code = code;
    ev.value = value;
    ev
}

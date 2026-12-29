use std::path::PathBuf;

use winit::{
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, ScrollSource},
};

use crate::backend::input::{
    self, AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState, Device,
    DeviceCapability, Event, GestureBeginEvent, GestureEndEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, InputBackend, InputTime, KeyState,
    KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent, PointerMotionAbsoluteEvent,
    PointerMotionEvent, ProximityState, TabletToolAxisEvent, TabletToolButtonEvent, TabletToolCapabilities,
    TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState,
    TabletToolType, TouchCancelEvent, TouchDownEvent, TouchEvent, TouchFrameEvent, TouchMotionEvent,
    TouchSlot, TouchUpEvent, UnusedEvent,
};
use winit::event::TabletToolKind;

/// Marker used to define the `InputBackend` types for the winit backend.
///
/// Note that host platforms may emit both [`InputEvent::PointerMotionAbsolute`](super::InputEvent::PointerMotionAbsolute)
/// and [`InputEvent::PointerMotion`](super::InputEvent::PointerMotion) events simultaneously
/// (e.g. Wayland `wl_pointer::motion` alongside `zwp_relative_pointer_v1::relative_motion`).
/// Downstream compositors should filter or select between them according to their pointer lock state.
#[derive(Debug)]
pub struct WinitInput;

/// Virtual input device used by the backend to associate input events
#[derive(PartialEq, Eq, Hash, Debug)]
pub struct WinitVirtualDevice;

impl Device for WinitVirtualDevice {
    fn id(&self) -> String {
        String::from("winit")
    }

    fn name(&self) -> String {
        String::from("winit virtual input")
    }

    fn has_capability(&self, capability: DeviceCapability) -> bool {
        matches!(
            capability,
            DeviceCapability::Keyboard
                | DeviceCapability::Pointer
                | DeviceCapability::Touch
                | DeviceCapability::Gesture
                | DeviceCapability::TabletTool
        )
    }

    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }

    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`KeyboardKeyEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitKeyboardInputEvent {
    pub(crate) time: InputTime,
    pub(crate) key: u32,
    pub(crate) count: u32,
    pub(crate) state: ElementState,
}

impl Event<WinitInput> for WinitKeyboardInputEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl KeyboardKeyEvent<WinitInput> for WinitKeyboardInputEvent {
    fn key_code(&self) -> Keycode {
        (self.key + 8).into()
    }

    fn state(&self) -> KeyState {
        self.state.into()
    }

    fn count(&self) -> u32 {
        self.count
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`PointerMotionEvent`]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WinitMouseRelativeMovedEvent {
    pub(crate) time: InputTime,
    pub(crate) delta: (f64, f64),
}

impl Event<WinitInput> for WinitMouseRelativeMovedEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl PointerMotionEvent<WinitInput> for WinitMouseRelativeMovedEvent {
    fn delta_x(&self) -> f64 {
        self.delta.0
    }

    fn delta_y(&self) -> f64 {
        self.delta.1
    }

    fn delta_x_unaccel(&self) -> f64 {
        self.delta.0
    }

    fn delta_y_unaccel(&self) -> f64 {
        self.delta.1
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`PointerMotionAbsoluteEvent`]
#[derive(Debug, Clone)]
pub struct WinitMouseMovedEvent {
    pub(crate) time: InputTime,
    pub(crate) position: RelativePosition,
    pub(crate) global_position: PhysicalPosition<f64>,
}

impl Event<WinitInput> for WinitMouseMovedEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl PointerMotionAbsoluteEvent<WinitInput> for WinitMouseMovedEvent {}
impl AbsolutePositionEvent<WinitInput> for WinitMouseMovedEvent {
    fn x(&self) -> f64 {
        self.global_position.x
    }

    fn y(&self) -> f64 {
        self.global_position.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        f64::max(self.position.x * width as f64, 0.0)
    }

    fn y_transformed(&self, height: i32) -> f64 {
        f64::max(self.position.y * height as f64, 0.0)
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`PointerAxisEvent`]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WinitMouseWheelEvent {
    pub(crate) time: InputTime,
    pub(crate) delta: MouseScrollDelta,
    pub(crate) source: ScrollSource,
}

impl Event<WinitInput> for WinitMouseWheelEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl PointerAxisEvent<WinitInput> for WinitMouseWheelEvent {
    fn source(&self) -> AxisSource {
        match self.source {
            ScrollSource::Wheel => AxisSource::Wheel,
            ScrollSource::Finger => AxisSource::Finger,
            ScrollSource::Momentum | ScrollSource::Unknown => AxisSource::Continuous,
            _ => AxisSource::Continuous,
        }
    }

    fn amount(&self, axis: Axis) -> Option<f64> {
        match (axis, self.delta) {
            (Axis::Horizontal, MouseScrollDelta::PixelDelta(delta)) => Some(-delta.x),
            (Axis::Vertical, MouseScrollDelta::PixelDelta(delta)) => Some(-delta.y),
            _ => None,
        }
    }

    // TODO: Use high-res scroll where backend supports it
    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        match (axis, self.delta) {
            (Axis::Horizontal, MouseScrollDelta::LineDelta(x, _)) => Some(-x as f64 * 120.),
            (Axis::Vertical, MouseScrollDelta::LineDelta(_, y)) => Some(-y as f64 * 120.),
            _ => None,
        }
    }

    // TODO: Implement with Wayland if `wl_pointer` version >= 9
    fn relative_direction(&self, _axis: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`PointerButtonEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitMouseInputEvent {
    pub(crate) time: InputTime,
    pub(crate) button: WinitMouseButton,
    pub(crate) state: ElementState,
    pub(crate) is_x11: bool,
}

impl Event<WinitInput> for WinitMouseInputEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl PointerButtonEvent<WinitInput> for WinitMouseInputEvent {
    fn button_code(&self) -> u32 {
        match self.button {
            WinitMouseButton::Left => 0x110,
            WinitMouseButton::Right => 0x111,
            WinitMouseButton::Middle => 0x112,
            WinitMouseButton::Forward => 0x115,
            WinitMouseButton::Back => 0x116,
            _ => {
                if self.is_x11 {
                    input::xorg_mouse_to_libinput(self.button as u32 + 1)
                } else {
                    self.button as u32 + 1
                }
            }
        }
    }

    fn state(&self) -> ButtonState {
        self.state.into()
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TouchDownEvent`]
#[derive(Debug, Clone)]
pub struct WinitTouchStartedEvent {
    pub(crate) time: InputTime,
    pub(crate) position: RelativePosition,
    pub(crate) global_position: PhysicalPosition<f64>,
    pub(crate) id: u64,
}

impl Event<WinitInput> for WinitTouchStartedEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl TouchDownEvent<WinitInput> for WinitTouchStartedEvent {}

impl TouchEvent<WinitInput> for WinitTouchStartedEvent {
    fn slot(&self) -> TouchSlot {
        Some(self.id as u32).into()
    }
}

impl AbsolutePositionEvent<WinitInput> for WinitTouchStartedEvent {
    fn x(&self) -> f64 {
        self.global_position.x
    }

    fn y(&self) -> f64 {
        self.global_position.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        f64::max(self.position.x * width as f64, 0.0)
    }

    fn y_transformed(&self, height: i32) -> f64 {
        f64::max(self.position.y * height as f64, 0.0)
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TouchMotionEvent`]
#[derive(Debug, Clone)]
pub struct WinitTouchMovedEvent {
    pub(crate) time: InputTime,
    pub(crate) position: RelativePosition,
    pub(crate) global_position: PhysicalPosition<f64>,
    pub(crate) id: u64,
}

impl Event<WinitInput> for WinitTouchMovedEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl TouchMotionEvent<WinitInput> for WinitTouchMovedEvent {}

impl TouchEvent<WinitInput> for WinitTouchMovedEvent {
    fn slot(&self) -> TouchSlot {
        Some(self.id as u32).into()
    }
}

impl AbsolutePositionEvent<WinitInput> for WinitTouchMovedEvent {
    fn x(&self) -> f64 {
        self.global_position.x
    }

    fn y(&self) -> f64 {
        self.global_position.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        f64::max(self.position.x * width as f64, 0.0)
    }

    fn y_transformed(&self, height: i32) -> f64 {
        f64::max(self.position.y * height as f64, 0.0)
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TouchUpEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitTouchEndedEvent {
    pub(crate) time: InputTime,
    pub(crate) id: u64,
}

impl Event<WinitInput> for WinitTouchEndedEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl TouchUpEvent<WinitInput> for WinitTouchEndedEvent {}

impl TouchEvent<WinitInput> for WinitTouchEndedEvent {
    fn slot(&self) -> TouchSlot {
        Some(self.id as u32).into()
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TouchCancelEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitTouchCancelledEvent {
    pub(crate) time: InputTime,
    pub(crate) id: u64,
}

impl Event<WinitInput> for WinitTouchCancelledEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl TouchCancelEvent<WinitInput> for WinitTouchCancelledEvent {}

impl TouchEvent<WinitInput> for WinitTouchCancelledEvent {
    fn slot(&self) -> TouchSlot {
        Some(self.id as u32).into()
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TouchFrameEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitTouchFrameEvent {
    pub(crate) time: InputTime,
}

impl Event<WinitInput> for WinitTouchFrameEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl TouchFrameEvent<WinitInput> for WinitTouchFrameEvent {}

/// Winit-Backend internal event wrapping `winit`'s types into a [`GesturePinchBeginEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitGesturePinchBeginEvent {
    pub(crate) time: InputTime,
}

impl Event<WinitInput> for WinitGesturePinchBeginEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl GestureBeginEvent<WinitInput> for WinitGesturePinchBeginEvent {
    fn fingers(&self) -> u32 {
        // Libinput only reports pinch gestures with 2 fingers, and winit-wayland also filters fingers != 2.
        2
    }
}

impl GesturePinchBeginEvent<WinitInput> for WinitGesturePinchBeginEvent {}

/// Winit-Backend internal event wrapping `winit`'s types into a [`GesturePinchUpdateEvent`]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WinitGesturePinchUpdateEvent {
    pub(crate) time: InputTime,
    pub(crate) scale: f64,
    pub(crate) rotation: f64,
    pub(crate) delta_x: f64,
    pub(crate) delta_y: f64,
}

impl Event<WinitInput> for WinitGesturePinchUpdateEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl GesturePinchUpdateEvent<WinitInput> for WinitGesturePinchUpdateEvent {
    fn scale(&self) -> f64 {
        self.scale
    }

    fn delta_x(&self) -> f64 {
        self.delta_x
    }

    fn delta_y(&self) -> f64 {
        self.delta_y
    }

    fn rotation(&self) -> f64 {
        self.rotation
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`GesturePinchEndEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitGesturePinchEndEvent {
    pub(crate) time: InputTime,
    pub(crate) cancelled: bool,
}

impl Event<WinitInput> for WinitGesturePinchEndEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl GestureEndEvent<WinitInput> for WinitGesturePinchEndEvent {
    fn cancelled(&self) -> bool {
        self.cancelled
    }
}

impl GesturePinchEndEvent<WinitInput> for WinitGesturePinchEndEvent {}

/// Winit-Backend internal event wrapping `winit`'s types into a [`GestureHoldBeginEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitGestureHoldBeginEvent {
    pub(crate) time: InputTime,
}

impl Event<WinitInput> for WinitGestureHoldBeginEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl GestureBeginEvent<WinitInput> for WinitGestureHoldBeginEvent {
    fn fingers(&self) -> u32 {
        // winit's HoldGesture carries no finger count; winit-wayland drops 1-finger holds, so every hold observed here has ≥ 2 fingers.
        2
    }
}

impl GestureHoldBeginEvent<WinitInput> for WinitGestureHoldBeginEvent {}

/// Winit-Backend internal event wrapping `winit`'s types into a [`GestureHoldEndEvent`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinitGestureHoldEndEvent {
    pub(crate) time: InputTime,
    pub(crate) cancelled: bool,
}

impl Event<WinitInput> for WinitGestureHoldEndEvent {
    fn time(&self) -> InputTime {
        self.time
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl GestureEndEvent<WinitInput> for WinitGestureHoldEndEvent {
    fn cancelled(&self) -> bool {
        self.cancelled
    }
}

impl GestureHoldEndEvent<WinitInput> for WinitGestureHoldEndEvent {}

impl From<ElementState> for KeyState {
    #[inline]
    fn from(state: ElementState) -> Self {
        match state {
            ElementState::Pressed => KeyState::Pressed,
            ElementState::Released => KeyState::Released,
        }
    }
}

impl From<ElementState> for ButtonState {
    #[inline]
    fn from(state: ElementState) -> Self {
        match state {
            ElementState::Pressed => ButtonState::Pressed,
            ElementState::Released => ButtonState::Released,
        }
    }
}

/// Position relative to the source window, so each coordinate lays inside
/// the range from [0;1].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RelativePosition {
    /// Position of the `x` relative to the window.
    x: f64,
    /// Position of the `y` relative to the window.
    y: f64,
}

impl RelativePosition {
    pub(crate) fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WinitTabletToolBase {
    pub(crate) time: InputTime,
    pub(crate) position: RelativePosition,
    pub(crate) global_position: PhysicalPosition<f64>,
    pub(crate) delta_x: f64,
    pub(crate) delta_y: f64,
    pub(crate) kind: TabletToolKind,
    pub(crate) pressure: Option<f64>,
    pub(crate) tilt: Option<(f64, f64)>,
    pub(crate) rotation: Option<f64>,
}

fn map_winit_tool_type(kind: TabletToolKind) -> TabletToolType {
    match kind {
        TabletToolKind::Pen => TabletToolType::Pen,
        TabletToolKind::Eraser => TabletToolType::Eraser,
        TabletToolKind::Brush => TabletToolType::Brush,
        TabletToolKind::Pencil => TabletToolType::Pencil,
        TabletToolKind::Airbrush => TabletToolType::Airbrush,
        TabletToolKind::Mouse => TabletToolType::Mouse,
        TabletToolKind::Lens => TabletToolType::Lens,
        _ => TabletToolType::Unknown,
    }
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TabletToolAxisEvent`]
#[derive(Debug, Clone)]
pub struct WinitTabletToolAxisEvent(pub(crate) WinitTabletToolBase);

/// Winit-Backend internal event wrapping `winit`'s types into a [`TabletToolProximityEvent`]
#[derive(Debug, Clone)]
pub struct WinitTabletToolProximityEvent {
    pub(crate) base: WinitTabletToolBase,
    pub(crate) state: ProximityState,
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TabletToolTipEvent`]
#[derive(Debug, Clone)]
pub struct WinitTabletToolTipEvent {
    pub(crate) base: WinitTabletToolBase,
    pub(crate) tip_state: TabletToolTipState,
}

/// Winit-Backend internal event wrapping `winit`'s types into a [`TabletToolButtonEvent`]
#[derive(Debug, Clone)]
pub struct WinitTabletToolButtonEvent {
    pub(crate) base: WinitTabletToolBase,
    pub(crate) button: u32,
    pub(crate) seat_button_count: u32,
    pub(crate) button_state: ButtonState,
}

macro_rules! impl_winit_tablet_tool {
    ($ty:ty, $field:tt) => {
        impl Event<WinitInput> for $ty {
            fn time(&self) -> InputTime {
                self.$field.time
            }

            fn device(&self) -> WinitVirtualDevice {
                WinitVirtualDevice
            }
        }

        impl AbsolutePositionEvent<WinitInput> for $ty {
            fn x(&self) -> f64 {
                self.$field.global_position.x
            }

            fn y(&self) -> f64 {
                self.$field.global_position.y
            }

            fn x_transformed(&self, width: i32) -> f64 {
                f64::max(self.$field.position.x * width as f64, 0.0)
            }

            fn y_transformed(&self, height: i32) -> f64 {
                f64::max(self.$field.position.y * height as f64, 0.0)
            }
        }

        impl TabletToolEvent<WinitInput> for $ty {
            fn tool(&self) -> TabletToolDescriptor {
                TabletToolDescriptor {
                    tool_type: map_winit_tool_type(self.$field.kind),
                    hardware_serial: match self.$field.kind {
                        TabletToolKind::Eraser => 2,
                        _ => 1,
                    },
                    hardware_id_wacom: 0,
                    capabilities: TabletToolCapabilities::PRESSURE
                        | TabletToolCapabilities::TILT
                        | TabletToolCapabilities::ROTATION,
                }
            }

            fn delta_x(&self) -> f64 {
                self.$field.delta_x
            }

            fn delta_y(&self) -> f64 {
                self.$field.delta_y
            }

            fn distance(&self) -> f64 {
                0.0
            }

            fn distance_has_changed(&self) -> bool {
                false
            }

            fn pressure(&self) -> f64 {
                self.$field.pressure.unwrap_or(0.0)
            }

            fn pressure_has_changed(&self) -> bool {
                self.$field.pressure.is_some()
            }

            fn slider_position(&self) -> f64 {
                0.0
            }

            fn slider_has_changed(&self) -> bool {
                false
            }

            fn tilt_x(&self) -> f64 {
                self.$field.tilt.map_or(0.0, |t| t.0)
            }

            fn tilt_x_has_changed(&self) -> bool {
                self.$field.tilt.is_some()
            }

            fn tilt_y(&self) -> f64 {
                self.$field.tilt.map_or(0.0, |t| t.1)
            }

            fn tilt_y_has_changed(&self) -> bool {
                self.$field.tilt.is_some()
            }

            fn rotation(&self) -> f64 {
                self.$field.rotation.unwrap_or(0.0)
            }

            fn rotation_has_changed(&self) -> bool {
                self.$field.rotation.is_some()
            }

            fn wheel_delta(&self) -> f64 {
                0.0
            }

            fn wheel_delta_discrete(&self) -> i32 {
                0
            }

            fn wheel_has_changed(&self) -> bool {
                false
            }
        }
    };
}

impl_winit_tablet_tool!(WinitTabletToolAxisEvent, 0);
impl_winit_tablet_tool!(WinitTabletToolProximityEvent, base);
impl_winit_tablet_tool!(WinitTabletToolTipEvent, base);
impl_winit_tablet_tool!(WinitTabletToolButtonEvent, base);

impl TabletToolAxisEvent<WinitInput> for WinitTabletToolAxisEvent {}

impl TabletToolProximityEvent<WinitInput> for WinitTabletToolProximityEvent {
    fn state(&self) -> ProximityState {
        self.state
    }
}

impl TabletToolTipEvent<WinitInput> for WinitTabletToolTipEvent {
    fn tip_state(&self) -> TabletToolTipState {
        self.tip_state
    }
}

impl TabletToolButtonEvent<WinitInput> for WinitTabletToolButtonEvent {
    fn button(&self) -> u32 {
        self.button
    }

    fn seat_button_count(&self) -> u32 {
        self.seat_button_count
    }

    fn button_state(&self) -> ButtonState {
        self.button_state
    }
}

impl InputBackend for WinitInput {
    type Device = WinitVirtualDevice;
    type KeyboardKeyEvent = WinitKeyboardInputEvent;
    type PointerAxisEvent = WinitMouseWheelEvent;
    type PointerButtonEvent = WinitMouseInputEvent;
    type PointerMotionEvent = WinitMouseRelativeMovedEvent;
    type PointerMotionAbsoluteEvent = WinitMouseMovedEvent;

    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = WinitGesturePinchBeginEvent;
    type GesturePinchUpdateEvent = WinitGesturePinchUpdateEvent;
    type GesturePinchEndEvent = WinitGesturePinchEndEvent;
    type GestureHoldBeginEvent = WinitGestureHoldBeginEvent;
    type GestureHoldEndEvent = WinitGestureHoldEndEvent;

    type TouchDownEvent = WinitTouchStartedEvent;
    type TouchUpEvent = WinitTouchEndedEvent;
    type TouchMotionEvent = WinitTouchMovedEvent;
    type TouchCancelEvent = WinitTouchCancelledEvent;
    type TouchFrameEvent = WinitTouchFrameEvent;
    type TabletToolAxisEvent = WinitTabletToolAxisEvent;
    type TabletToolProximityEvent = WinitTabletToolProximityEvent;
    type TabletToolTipEvent = WinitTabletToolTipEvent;
    type TabletToolButtonEvent = WinitTabletToolButtonEvent;
    type TabletPadButtonEvent = UnusedEvent;
    type TabletPadRingEvent = UnusedEvent;
    type TabletPadStripEvent = UnusedEvent;

    type SwitchToggleEvent = UnusedEvent;

    type SpecialEvent = UnusedEvent;
}

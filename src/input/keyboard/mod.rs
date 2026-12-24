//! Keyboard-related types for smithay's input abstraction

use crate::backend::input::{InputTime, KeyState};
use crate::utils::{IsAlive, SERIAL_COUNTER, Serial};
use downcast_rs::{Downcast, impl_downcast};
use std::collections::{HashMap, HashSet};
#[cfg(feature = "wayland_frontend")]
use std::sync::RwLock;
use std::{
    default::Default,
    fmt, io,
    sync::{Arc, Mutex},
};
use thiserror::Error;
use tracing::{debug, info, info_span, instrument, trace};

use xkbcommon::xkb::ffi::XKB_STATE_LAYOUT_EFFECTIVE;
pub use xkbcommon::xkb::{self, ContextFlags, Keycode, Keysym, keysyms};

use super::{
    Seat, SeatHandler,
    grab_stack::{Deferred, GrabEntry, GrabStack, NewGrab, Position, split_next},
};
use std::any::TypeId;

#[cfg(feature = "wayland_frontend")]
use wayland_server::{Resource, Weak};
#[cfg(feature = "wayland_frontend")]
mod keymap_file;
#[cfg(feature = "wayland_frontend")]
pub use keymap_file::{KeymapFile, KeymapFileId};

mod modifiers_state;
pub use modifiers_state::{ModifiersState, SerializedMods};

mod xkb_config;
pub use xkb_config::XkbConfig;

pub mod repeat;

/// Trait representing object that can receive keyboard interactions
pub trait KeyboardTarget<D>: IsAlive + fmt::Debug + Send
where
    D: SeatHandler,
{
    /// Keyboard focus of a given seat was assigned to this handler
    fn enter(&self, seat: &Seat<D>, data: &mut D, keys: Vec<KeysymHandle<'_>>, serial: Serial);
    /// The keyboard focus of a given seat left this handler
    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial);
    /// A key was pressed on a keyboard from a given seat
    fn key(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: InputTime,
    );
    /// A key held on a keyboard from a given seat is being repeated by the compositor
    fn key_repeat(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        key: KeysymHandle<'_>,
        serial: Serial,
        time: InputTime,
    );
    /// Hold modifiers were changed on a keyboard from a given seat
    fn modifiers(&self, seat: &Seat<D>, data: &mut D, modifiers: ModifiersState, serial: Serial);
    /// Keyboard focus of a given seat moved from another handler to this handler
    fn replace(
        &self,
        replaced: <D as SeatHandler>::KeyboardFocus,
        seat: &Seat<D>,
        data: &mut D,
        keys: Vec<KeysymHandle<'_>>,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        KeyboardTarget::<D>::leave(&replaced, seat, data, serial);
        KeyboardTarget::<D>::enter(self, seat, data, keys, serial);
        KeyboardTarget::<D>::modifiers(self, seat, data, modifiers, serial);
    }
}

/// Mapping of the led of a keymap
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedMapping {
    /// Index of the NUMLOCK led
    pub num: Option<xkb::LedIndex>,
    /// Index of the CAPSLOCK led
    pub caps: Option<xkb::LedIndex>,
    /// Index of the SCROLLLOCK led
    pub scroll: Option<xkb::LedIndex>,
}

impl LedMapping {
    /// Get the mapping from a keymap
    pub fn from_keymap(keymap: &xkb::Keymap) -> Self {
        Self {
            num: match keymap.led_get_index(xkb::LED_NAME_NUM) {
                xkb::LED_INVALID => None,
                index => Some(index),
            },
            caps: match keymap.led_get_index(xkb::LED_NAME_CAPS) {
                xkb::LED_INVALID => None,
                index => Some(index),
            },
            scroll: match keymap.led_get_index(xkb::LED_NAME_SCROLL) {
                xkb::LED_INVALID => None,
                index => Some(index),
            },
        }
    }
}

/// Current state of the led when available
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct LedState {
    /// State of NUMLOCK led
    pub num: Option<bool>,
    /// State of CAPSLOCK led
    pub caps: Option<bool>,
    /// State of SCROLLLOCK led
    pub scroll: Option<bool>,
}

impl LedState {
    /// Update the led state from an xkb state and mapping
    ///
    /// Returns whether the led state changed
    pub fn update_with(&mut self, state: &xkb::State, mapping: &LedMapping) -> bool {
        let previous_state = *self;
        self.num = mapping.num.map(|idx| state.led_index_is_active(idx));
        self.caps = mapping.caps.map(|idx| state.led_index_is_active(idx));
        self.scroll = mapping.scroll.map(|idx| state.led_index_is_active(idx));
        *self != previous_state
    }

    /// Initialize the led state from an xkb state and mapping
    pub fn from_state(state: &xkb::State, mapping: &LedMapping) -> Self {
        let mut led_state = LedState::default();
        led_state.update_with(state, mapping);
        led_state
    }
}

/// An xkbcommon context, keymap, and state, that can be sent to another
/// thread, but should not have additional ref-counts kept on one thread.
pub struct Xkb {
    context: xkb::Context,
    keymap: xkb::Keymap,
    state: xkb::State,
}

impl Xkb {
    /// The xkbcommon context.
    ///
    /// # Safety
    /// A ref-count of the context should not outlive the `Xkb`
    pub unsafe fn context(&self) -> &xkb::Context {
        &self.context
    }

    /// The xkbcommon keymap.
    ///
    /// # Safety
    /// A ref-count of the keymap should not outlive the `Xkb`
    pub unsafe fn keymap(&self) -> &xkb::Keymap {
        &self.keymap
    }

    /// The xkbcommon state.
    ///
    /// # Safety
    /// A ref-count of the state should not outlive the `Xkb`
    pub unsafe fn state(&self) -> &xkb::State {
        &self.state
    }

    /// The active keymap as `XKB_KEYMAP_FORMAT_TEXT_V1`.
    ///
    /// This identical to what gets sent to clients, so it can be compared
    /// against keymaps received from them.
    pub fn keymap_as_string(&self) -> String {
        self.keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
    }

    /// Get the active layout of the keyboard.
    pub fn active_layout(&self) -> Layout {
        (0..self.keymap.num_layouts())
            .find(|&idx| self.state.layout_index_is_active(idx, XKB_STATE_LAYOUT_EFFECTIVE))
            .map(Layout)
            .unwrap_or_default()
    }

    /// Get the human readable name for the layout.
    pub fn layout_name(&self, layout: Layout) -> &str {
        self.keymap.layout_get_name(layout.0)
    }

    /// Iterate over layouts present in the keymap.
    pub fn layouts(&self) -> impl Iterator<Item = Layout> + use<> {
        (0..self.keymap.num_layouts()).map(Layout)
    }

    /// Returns the syms for the underlying keycode without any modifications by the current keymap
    /// state applied.
    pub fn raw_syms_for_key_in_layout(&self, keycode: Keycode, layout: Layout) -> &[Keysym] {
        self.keymap.key_get_syms_by_level(keycode, layout.0, 0)
    }
}

impl fmt::Debug for Xkb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Xkb")
            .field("context", &self.context.get_raw_ptr())
            .field("keymap", &self.keymap.get_raw_ptr())
            .field("state", &self.state.get_raw_ptr())
            .finish()
    }
}

// This is OK because all parts of `xkb` will remain on the
// same thread
unsafe impl Send for Xkb {}

/// Identifies which input source a key event comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyboardSource {
    /// The physical keyboard(s) driven directly by the compositor's input backend.
    Physical,
    /// An auxiliary input source (e.g. a `zwp_virtual_keyboard_v1` instance or a libei
    /// connection), distinguished by a compositor-assigned opaque id.
    Auxiliary(u64),
}

impl KeyboardSource {
    /// The default source used by [`KeyboardHandle::input`] (the physical keyboard).
    pub const MAIN: KeyboardSource = KeyboardSource::Physical;

    /// Mint a fresh, process-unique auxiliary source.
    pub fn new_auxiliary() -> Self {
        static NEXT_AUX_SOURCE: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(1);
        KeyboardSource::Auxiliary(NEXT_AUX_SOURCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

pub(crate) struct KbdInternal<D: SeatHandler> {
    pub(crate) focus: Option<(<D as SeatHandler>::KeyboardFocus, Serial)>,
    pending_focus: Option<<D as SeatHandler>::KeyboardFocus>,
    pub(crate) pressed_keys: HashSet<Keycode>,
    pub(crate) key_sources: HashMap<Keycode, HashSet<KeyboardSource>>,
    pub(crate) forwarded_pressed_keys: HashSet<Keycode>,
    /// Keys that the focused client considers pressed
    ///
    /// Unlike `forwarded_pressed_keys`, this excludes presses swallowed by a grab.
    /// Updated on focus change as well, as the new focus receives the held keys in `enter`.
    delivered_pressed_keys: HashSet<Keycode>,
    pub(crate) mods_state: ModifiersState,
    xkb: Arc<Mutex<Xkb>>,
    pub(crate) repeat_rate: i32,
    pub(crate) repeat_delay: i32,
    compositor_side_repeat: bool,
    led_mapping: LedMapping,
    pub(crate) led_state: LedState,
}

// focus_hook does not implement debug, so we have to impl Debug manually
impl<D: SeatHandler> fmt::Debug for KbdInternal<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KbdInternal")
            .field("focus", &self.focus)
            .field("pending_focus", &self.pending_focus)
            .field("pressed_keys", &self.pressed_keys)
            .field("forwarded_pressed_keys", &self.forwarded_pressed_keys)
            .field("delivered_pressed_keys", &self.delivered_pressed_keys)
            .field("mods_state", &self.mods_state)
            .field("xkb", &self.xkb)
            .field("repeat_rate", &self.repeat_rate)
            .field("repeat_delay", &self.repeat_delay)
            .field("compositor_side_repeat", &self.compositor_side_repeat)
            .finish()
    }
}

impl<D: SeatHandler + 'static> KbdInternal<D> {
    fn new(
        xkb_config: XkbConfig<'_>,
        repeat_rate: i32,
        repeat_delay: i32,
        context_flags: ContextFlags,
    ) -> Result<KbdInternal<D>, ()> {
        // we create a new context for each keyboard because libxkbcommon is actually NOT threadsafe
        // so confining it inside the KbdInternal allows us to use Rusts mutability rules to make
        // sure nothing goes wrong.
        //
        // FIXME: This is an issue with the xkbcommon-rs crate that does not reflect this
        // non-threadsafety properly.
        let context = xkb::Context::new(context_flags);
        let keymap = xkb_config.compile_keymap(&context)?;
        let state = xkb::State::new(&keymap);
        let led_mapping = LedMapping::from_keymap(&keymap);
        let led_state = LedState::from_state(&state, &led_mapping);
        Ok(KbdInternal {
            focus: None,
            pending_focus: None,
            pressed_keys: HashSet::new(),
            key_sources: HashMap::new(),
            forwarded_pressed_keys: HashSet::new(),
            delivered_pressed_keys: HashSet::new(),
            mods_state: ModifiersState::default(),
            xkb: Arc::new(Mutex::new(Xkb {
                context,
                keymap,
                state,
            })),
            repeat_rate,
            repeat_delay,
            compositor_side_repeat: false,
            led_mapping,
            led_state,
        })
    }

    /// The repeat rate to advertise to a `wl_keyboard` of the given version
    ///
    /// Rate 0 tells `wl_keyboard` v10+ clients that the compositor repeats keys.
    #[cfg(feature = "wayland_frontend")]
    pub(crate) fn advertised_repeat_rate(&self, version: u32) -> i32 {
        if self.compositor_side_repeat && version >= 10 {
            0
        } else {
            self.repeat_rate
        }
    }

    // Feed a key event from `source` into the shared seat state. Returns
    // `(modifiers_changed, leds_changed, is_transition)`.
    //
    // `is_transition` is `true` only when this event actually changes the combined pressed set
    // i.e. the first source to press a keycode, or the last source to release it.
    fn key_input(&mut self, source: KeyboardSource, keycode: Keycode, state: KeyState) -> (bool, bool, bool) {
        // track pressed keys per source, the seat xkb only follows the *combined* set
        let direction = match state {
            KeyState::Pressed => {
                let holders = self.key_sources.entry(keycode).or_default();
                let was_held = !holders.is_empty();
                holders.insert(source);
                if was_held {
                    // already down from another source: absorb
                    return (false, false, false);
                }
                self.pressed_keys.insert(keycode);
                xkb::KeyDirection::Down
            }
            KeyState::Released => {
                match self.key_sources.get_mut(&keycode) {
                    Some(holders) => {
                        holders.remove(&source);
                        if !holders.is_empty() {
                            // still held by another source: absorb
                            return (false, false, false);
                        }
                        self.key_sources.remove(&keycode);
                        self.pressed_keys.remove(&keycode);
                        xkb::KeyDirection::Up
                    }
                    // not tracked as held: absorb
                    None => return (false, false, false),
                }
            }
        };

        // update state
        // Offset the keycode by 8, as the evdev XKB rules reflect X's
        // broken keycode system, which starts at 8.
        let mut xkb = self.xkb.lock().unwrap();
        let state_components = xkb.state.update_key(keycode, direction);
        let modifiers_changed = state_components != 0;
        if modifiers_changed {
            self.mods_state.update_with(&xkb.state);
        }
        let leds_changed = self.led_state.update_with(&xkb.state, &self.led_mapping);
        (modifiers_changed, leds_changed, true)
    }

    /// Release every keycode currently held by `source`, as if the source sent a release for
    /// each. A keycode only actually transitions up (and gets forwarded) if no other source is
    /// still holding it. Returns the keycodes that transitioned up, so the caller can forward
    /// the releases to the focused client.
    fn release_source_keys(&mut self, source: KeyboardSource) -> Vec<Keycode> {
        let held: Vec<Keycode> = self
            .key_sources
            .iter()
            .filter(|(_, holders)| holders.contains(&source))
            .map(|(keycode, _)| *keycode)
            .collect();
        let mut transitioned = Vec::new();
        for keycode in held {
            let (_, _, is_transition) = self.key_input(source, keycode, KeyState::Released);
            if is_transition {
                transitioned.push(keycode);
            }
        }
        transitioned
    }

    /// The forwarded held keys and modifier state to announce to a newly-focused target on a
    /// focus change, from the seat's shared state.
    fn focus_enter_state(&self) -> (Vec<KeysymHandle<'_>>, ModifiersState) {
        (
            self.forwarded_pressed_keys
                .iter()
                .map(|keycode| KeysymHandle {
                    xkb: &self.xkb,
                    keycode: *keycode,
                })
                .collect(),
            self.mods_state,
        )
    }
}

/// Errors that can be encountered when creating a keyboard handler
#[derive(Debug, Error)]
pub enum Error {
    /// libxkbcommon could not load the specified keymap
    #[error("Libxkbcommon could not load the specified keymap")]
    BadKeymap,
    /// Smithay could not create a tempfile to share the keymap with clients
    #[error("Failed to create tempfile to share the keymap: {0}")]
    IoError(io::Error),
}

type FocusOf<D> = Option<<D as SeatHandler>::KeyboardFocus>;
type KeyboardGrabStack<D> = GrabStack<dyn KeyboardGrab<D>, FocusOf<D>>;

pub(crate) struct KbdRc<D: SeatHandler> {
    pub(crate) internal: Mutex<KbdInternal<D>>,
    // NOTE: If both grab and internal mutex are held, grab should be acquired first.
    // And internal mutex should not be held over a callback.
    grab: Mutex<KeyboardGrabStack<D>>,
    #[cfg(feature = "wayland_frontend")]
    pub(crate) keymap: Mutex<KeymapFile>,
    #[cfg(feature = "wayland_frontend")]
    pub(crate) known_kbds: Mutex<Vec<Weak<wayland_server::protocol::wl_keyboard::WlKeyboard>>>,
    #[cfg(feature = "wayland_frontend")]
    pub(crate) last_enter: Mutex<Option<Serial>>,
    pub(crate) span: tracing::Span,
    #[cfg(feature = "wayland_frontend")]
    pub(crate) active_keymap: RwLock<KeymapFileId>,
}

#[cfg(not(feature = "wayland_frontend"))]
impl<D: SeatHandler> fmt::Debug for KbdRc<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KbdRc")
            .field("internal", &self.internal)
            .field("grab", &self.grab)
            .finish()
    }
}

#[cfg(feature = "wayland_frontend")]
impl<D: SeatHandler> fmt::Debug for KbdRc<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KbdRc")
            .field("internal", &self.internal)
            .field("grab", &self.grab)
            .field("keymap", &self.keymap)
            .field("known_kbds", &self.known_kbds)
            .field("last_enter", &self.last_enter)
            .finish()
    }
}

/// Handle to the underlying keycode to allow for different conversions
pub struct KeysymHandle<'a> {
    xkb: &'a Mutex<Xkb>,
    keycode: Keycode,
}

impl<'a> KeysymHandle<'a> {
    /// Create a new keymap handle for given xkb mutex and keycode
    pub fn new(xkb: &'a Mutex<Xkb>, keycode: Keycode) -> Self {
        Self { xkb, keycode }
    }
}

impl fmt::Debug for KeysymHandle<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.keycode)
    }
}

impl<'a> KeysymHandle<'a> {
    /// Get the reference to the xkb state.
    pub fn xkb(&self) -> &Mutex<Xkb> {
        self.xkb
    }

    /// Returns the sym for the underlying keycode with all modifications by the current keymap state applied.
    ///
    /// This function is similar to [`KeysymHandle::modified_syms`], but is intended for cases where the user
    /// does not want to or cannot handle multiple keysyms.
    ///
    /// If the key does not have exactly one keysym, returns [`keysyms::KEY_NoSymbol`].
    pub fn modified_sym(&self) -> Keysym {
        self.xkb.lock().unwrap().state.key_get_one_sym(self.keycode)
    }

    /// Returns the syms for the underlying keycode with all modifications by the current keymap state applied.
    pub fn modified_syms(&self) -> Vec<Keysym> {
        self.xkb.lock().unwrap().state.key_get_syms(self.keycode).to_vec()
    }

    /// Returns the syms for the underlying keycode without any modifications by the current keymap state applied.
    pub fn raw_syms(&self) -> Vec<Keysym> {
        let xkb = self.xkb.lock().unwrap();
        xkb.keymap
            .key_get_syms_by_level(self.keycode, xkb.state.key_get_layout(self.keycode), 0)
            .to_vec()
    }

    /// Get the raw latin keysym or fallback to current raw keysym.
    ///
    /// This method is handy to implement layout agnostic bindings. Keep in mind that
    /// it could be not-ideal to use just this function, since some layouts utilize non-standard
    /// shift levels and you should look into [`Self::modified_sym`] first.
    ///
    /// The `None` is returned when the underlying keycode doesn't produce a valid keysym.
    pub fn raw_latin_sym_or_raw_current_sym(&self) -> Option<Keysym> {
        let xkb = self.xkb.lock().unwrap();
        let effective_layout = Layout(xkb.state.key_get_layout(self.keycode));

        // don't call `self.raw_syms()` to avoid a deadlock
        // and an unnecessary allocation into a Vec
        let raw_syms =
            xkb.keymap
                .key_get_syms_by_level(self.keycode, xkb.state.key_get_layout(self.keycode), 0);
        // NOTE: There's always a keysym in the current layout given that we have modified_sym.
        let base_sym = *raw_syms.first()?;

        // If the character is ascii or non-printable, return it.
        if base_sym.key_char().map(|ch| ch.is_ascii()).unwrap_or(true) {
            return Some(base_sym);
        };

        // Try to look other layouts and find the one with ascii character.
        for layout in xkb.layouts() {
            if layout == effective_layout {
                continue;
            }

            if let Some(keysym) = xkb.raw_syms_for_key_in_layout(self.keycode, layout).first() {
                // NOTE: Only check for ascii non-control characters, since control ones are
                // layout agnostic.
                if keysym
                    .key_char()
                    .map(|key| key.is_ascii() && !key.is_ascii_control())
                    .unwrap_or(false)
                {
                    return Some(*keysym);
                }
            }
        }

        Some(base_sym)
    }

    /// Returns the raw code in X keycode system (shifted by 8)
    pub fn raw_code(&'a self) -> Keycode {
        self.keycode
    }
}

/// The currently active state of the Xkb.
pub struct XkbContext<'a> {
    xkb: &'a Mutex<Xkb>,
    mods_state: &'a mut ModifiersState,
    mods_changed: &'a mut bool,
    leds_state: &'a mut LedState,
    leds_changed: &'a mut bool,
    leds_mapping: &'a LedMapping,
}

impl XkbContext<'_> {
    /// Get the reference to the xkb state.
    pub fn xkb(&self) -> &Mutex<Xkb> {
        self.xkb
    }

    /// Set layout of the keyboard to the given index.
    pub fn set_layout(&mut self, layout: Layout) {
        let mut xkb = self.xkb.lock().unwrap();

        let state = xkb.state.update_mask(
            self.mods_state.serialized.depressed,
            self.mods_state.serialized.latched,
            self.mods_state.serialized.locked,
            0,
            0,
            layout.0,
        );

        if state != 0 {
            self.mods_state.update_with(&xkb.state);
            *self.mods_changed = true;
        }

        *self.leds_changed = self.leds_state.update_with(&xkb.state, self.leds_mapping);
    }

    /// Set the modifier state from raw masks.
    ///
    /// The arguments are the raw xkb depressed, latched and locked modifier
    /// masks, and the locked layout group index, e.g. as specified by the
    /// `modifiers` request of `zwp_virtual_keyboard_v1`.
    pub fn set_modifier_mask(
        &mut self,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    ) {
        let mut xkb = self.xkb.lock().unwrap();

        let state = xkb
            .state
            .update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);

        if state != 0 {
            self.mods_state.update_with(&xkb.state);
            *self.mods_changed = true;
        }

        *self.leds_changed = self.leds_state.update_with(&xkb.state, self.leds_mapping);
    }

    /// Switches layout forward cycling when it reaches the end.
    pub fn cycle_next_layout(&mut self) {
        let xkb = self.xkb.lock().unwrap();
        let next_layout = (xkb.active_layout().0 + 1) % xkb.keymap.num_layouts();
        drop(xkb);
        self.set_layout(Layout(next_layout));
    }

    /// Switches layout backward cycling when it reaches the start.
    pub fn cycle_prev_layout(&mut self) {
        let xkb = self.xkb.lock().unwrap();
        let num_layouts = xkb.keymap.num_layouts();
        let next_layout = (num_layouts + xkb.active_layout().0 - 1) % num_layouts;
        drop(xkb);
        self.set_layout(Layout(next_layout));
    }
}

impl fmt::Debug for XkbContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XkbContext")
            .field("mods_state", &self.mods_state)
            .field("mods_changed", &self.mods_changed)
            .finish()
    }
}

/// Reference to the XkbLayout in the active keymap.
///
/// The layout may become invalid after calling [`KeyboardHandle::set_xkb_config`]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout(pub xkb::LayoutIndex);

/// Result for key input filtering (see [`KeyboardHandle::input`])
#[derive(Debug)]
pub enum FilterResult<T> {
    /// Forward the given keycode to the client
    Forward,
    /// Do not forward and return value
    Intercept(T),
}

/// Data about the event that started the grab.
pub struct GrabStartData<D: SeatHandler> {
    /// The focused surface, if any, at the start of the grab.
    pub focus: Option<<D as SeatHandler>::KeyboardFocus>,
}

impl<D: SeatHandler + 'static> fmt::Debug for GrabStartData<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrabStartData")
            .field("focus", &self.focus)
            .finish()
    }
}

impl<D: SeatHandler + 'static> Clone for GrabStartData<D> {
    fn clone(&self) -> Self {
        GrabStartData {
            focus: self.focus.clone(),
        }
    }
}

/// A trait to implement a keyboard grab
///
/// In some context, it is necessary to temporarily change the behavior of the keyboard. This is
/// typically known as a keyboard grab. A example would be, during a popup grab the keyboard focus
/// will not be changed and stay on the grabbed popup.
///
/// This trait is the interface to intercept regular keyboard events and change them as needed, its
/// interface mimics the [`KeyboardHandle`] interface.
///
/// If your logic decides that the grab should end, both [`KeyboardInnerHandle`] and [`KeyboardHandle`] have
/// a method to change it.
///
/// When your grab ends (either as you requested it or if it was forcefully cancelled by the server),
/// the struct implementing this trait will be dropped. As such you should put clean-up logic in the destructor,
/// rather than trying to guess when the grab will end.
pub trait KeyboardGrab<D: SeatHandler>: Send + Downcast {
    /// An input was reported.
    ///
    /// `modifiers` are only passed when their state actually changes. The modifier must be
    /// sent after the key event.
    #[allow(clippy::too_many_arguments)]
    fn input(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        state: KeyState,
        modifiers: Option<ModifiersState>,
        serial: Serial,
        time: InputTime,
    );

    /// A compositor-side key repeat was reported.
    ///
    /// Call [`KeyboardInnerHandle::input_repeat`] to forward it to the next grab or the focused client.
    /// A grab that swallows key presses in [`KeyboardGrab::input`] should likely swallow
    /// their repeats too.
    fn input_repeat(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        serial: Serial,
        time: InputTime,
    );

    /// A focus change was requested.
    fn set_focus(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        focus: Option<<D as SeatHandler>::KeyboardFocus>,
        serial: Serial,
    );

    /// The data about the event that started the grab.
    fn start_data(&self) -> &GrabStartData<D>;

    /// The grab has been unset or replaced with another grab.
    fn unset(&mut self, data: &mut D);

    /// Whether this grab belongs to a protocol object rather than to a user interaction.
    ///
    /// Most grabs are something the user is in the middle of, like an open popup. They are started
    /// by an input event and can be cancelled by the compositor at any point. A persistent grab is
    /// a standing redirection instead, that stays for as long as the object that asked for it
    /// does, and that only its owner can end. The keyboard grab of an input method is one.
    ///
    /// Persistent grabs are passed events like any other grab, but they are not what
    /// [`KeyboardHandle::is_grabbed`], [`KeyboardHandle::with_grab`] and
    /// [`KeyboardHandle::unset_grab`] are about.
    fn persistent(&self) -> bool {
        false
    }
}

impl_downcast!(KeyboardGrab<D> where D: SeatHandler);

/// An handle to a keyboard handler
///
/// It can be cloned and all clones manipulate the same internal state.
///
/// This handle gives you 2 main ways to interact with the keyboard handling:
///
/// - set the current focus for this keyboard: designing the surface that will receive the key inputs
///   using the [`KeyboardHandle::set_focus`] method.
/// - process key inputs from the input backend, allowing them to be caught at the compositor-level
///   or forwarded to the client. See the documentation of the [`KeyboardHandle::input`] method for
///   details.
pub struct KeyboardHandle<D: SeatHandler> {
    pub(crate) arc: Arc<KbdRc<D>>,
}

impl<D: SeatHandler> fmt::Debug for KeyboardHandle<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyboardHandle").field("arc", &self.arc).finish()
    }
}

impl<D: SeatHandler> Clone for KeyboardHandle<D> {
    #[inline]
    fn clone(&self) -> Self {
        KeyboardHandle {
            arc: self.arc.clone(),
        }
    }
}

impl<D: SeatHandler> ::std::cmp::PartialEq for KeyboardHandle<D> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.arc, &other.arc)
    }
}

impl<D: SeatHandler + 'static> KeyboardHandle<D> {
    /// Create a keyboard handler from a set of RMLVO rules
    pub(crate) fn new(
        xkb_config: XkbConfig<'_>,
        repeat_delay: i32,
        repeat_rate: i32,
        context_flags: ContextFlags,
    ) -> Result<Self, Error> {
        let span = info_span!("input_keyboard");
        let _guard = span.enter();

        info!("Initializing a xkbcommon handler with keymap query");
        let internal =
            KbdInternal::new(xkb_config, repeat_rate, repeat_delay, context_flags).map_err(|_| {
                debug!("Loading keymap failed");
                Error::BadKeymap
            })?;

        let xkb = internal.xkb.lock().unwrap();

        info!(name = xkb.keymap.layouts().next(), "Loaded Keymap");

        #[cfg(feature = "wayland_frontend")]
        let keymap_file = KeymapFile::new(&xkb.keymap);
        #[cfg(feature = "wayland_frontend")]
        let active_keymap = keymap_file.id();

        drop(xkb);
        drop(_guard);
        Ok(Self {
            arc: Arc::new(KbdRc {
                internal: Mutex::new(internal),
                grab: Mutex::new(GrabStack::new()),
                #[cfg(feature = "wayland_frontend")]
                keymap: Mutex::new(keymap_file),
                #[cfg(feature = "wayland_frontend")]
                known_kbds: Mutex::new(Vec::new()),
                #[cfg(feature = "wayland_frontend")]
                last_enter: Mutex::new(None),
                #[cfg(feature = "wayland_frontend")]
                active_keymap: RwLock::new(active_keymap),
                span,
            }),
        })
    }

    #[cfg(feature = "wayland_frontend")]
    #[instrument(parent = &self.arc.span, skip(self, data, keymap_file))]
    pub(crate) fn change_keymap(
        &self,
        data: &mut D,
        focus: &Option<&mut <D as SeatHandler>::KeyboardFocus>,
        keymap_file: KeymapFile,
        mods: ModifiersState,
    ) {
        let mut keymap_file_lock = self.arc.keymap.lock().unwrap();
        *keymap_file_lock = keymap_file;

        self.send_keymap(data, focus, &keymap_file_lock, mods);
    }

    /// Send a new wl_keyboard keymap, without updating the internal keymap.
    ///
    /// Returns `true` if the keymap changed from the previous keymap.
    #[cfg(feature = "wayland_frontend")]
    #[instrument(parent = &self.arc.span, skip(self, data, keymap_file))]
    pub(crate) fn send_keymap(
        &self,
        data: &mut D,
        focus: &Option<&mut <D as SeatHandler>::KeyboardFocus>,
        keymap_file: &KeymapFile,
        mods: ModifiersState,
    ) -> bool {
        use std::os::unix::io::AsFd;
        use tracing::warn;
        use wayland_server::{Resource, protocol::wl_keyboard::KeymapFormat};

        // Ignore request which do not change the keymap.
        let new_id = keymap_file.id();
        if new_id == *self.arc.active_keymap.read().unwrap() {
            return false;
        }
        *self.arc.active_keymap.write().unwrap() = new_id;

        // Update keymap for every wl_keyboard.
        let known_kbds = &self.arc.known_kbds;
        for kbd in &*known_kbds.lock().unwrap() {
            let Ok(kbd) = kbd.upgrade() else {
                continue;
            };

            let res = keymap_file.with_fd(kbd.version() >= 7, |fd, size| {
                kbd.keymap(KeymapFormat::XkbV1, fd.as_fd(), size as u32)
            });
            if let Err(e) = res {
                warn!(
                    err = ?e,
                    "Failed to send keymap to client"
                );
            }
        }

        // Send updated modifiers.
        let seat = self.get_seat(data);
        if let Some(focus) = focus {
            focus.modifiers(&seat, data, mods, SERIAL_COUNTER.next_serial());
        }

        true
    }

    fn update_xkb_state(
        &self,
        data: &mut D,
        keymap: xkb::Keymap,
        #[cfg(feature = "wayland_frontend")] keymap_file: Option<KeymapFile>,
    ) {
        #[cfg(feature = "wayland_frontend")]
        let keymap_file = keymap_file.unwrap_or_else(|| KeymapFile::new(&keymap));

        let mut internal = self.arc.internal.lock().unwrap();

        let mut state = xkb::State::new(&keymap);
        for key in &internal.pressed_keys {
            state.update_key(*key, xkb::KeyDirection::Down);
        }

        let led_mapping = LedMapping::from_keymap(&keymap);
        internal.led_mapping = led_mapping;
        internal.mods_state.update_with(&state);
        let leds_changed = internal.led_state.update_with(&state, &led_mapping);
        let mut xkb = internal.xkb.lock().unwrap();
        xkb.keymap = keymap.clone();
        xkb.state = state;
        drop(xkb);

        let mods = internal.mods_state;
        let focus = internal.focus.as_mut().map(|(focus, _)| focus);

        #[cfg(not(feature = "wayland_frontend"))]
        if let Some(focus) = focus.as_ref() {
            let seat = self.get_seat(data);
            focus.modifiers(&seat, data, mods, SERIAL_COUNTER.next_serial());
        };

        #[cfg(feature = "wayland_frontend")]
        self.change_keymap(data, &focus, keymap_file, mods);

        if leds_changed {
            let led_state = internal.led_state;
            std::mem::drop(internal);
            let seat = self.get_seat(data);
            data.led_state_changed(&seat, led_state);
        }
    }

    /// Change the [`Keymap`](xkb::Keymap) used by the keyboard.
    ///
    /// The input is a keymap in XKB_KEYMAP_FORMAT_TEXT_V1 format.
    pub fn set_keymap_from_string(&self, data: &mut D, keymap: String) -> Result<(), Error> {
        // Construct the Keymap internally instead of accepting one as input
        // because libxkbcommon is not thread-safe.
        let keymap = xkb::Keymap::new_from_string(
            &self.arc.internal.lock().unwrap().xkb.lock().unwrap().context,
            keymap,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            debug!("Loading keymap from string failed");
            Error::BadKeymap
        })?;
        self.update_xkb_state(
            data,
            keymap,
            #[cfg(feature = "wayland_frontend")]
            None,
        );
        Ok(())
    }

    /// Change the [`Keymap`](xkb::Keymap) used by the keyboard.
    ///
    /// The input is a [`KeymapFile`] in XKB_KEYMAP_FORMAT_TEXT_V1 format.
    #[cfg(feature = "wayland_frontend")]
    pub fn set_keymap_from_keymap_file(&self, data: &mut D, keymap_file: KeymapFile) -> Result<(), Error> {
        // Construct the Keymap internally instead of accepting one as input
        // because libxkbcommon is not thread-safe.
        let keymap = xkb::Keymap::new_from_string(
            &self.arc.internal.lock().unwrap().xkb.lock().unwrap().context,
            // TODO: Shouldn't require cloning allocation: https://github.com/rust-x-bindings/xkbcommon-rs/pull/75
            keymap_file.as_str().to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            debug!("Loading keymap from string failed");
            Error::BadKeymap
        })?;
        self.update_xkb_state(data, keymap, Some(keymap_file));
        Ok(())
    }

    /// Change the [`XkbConfig`] used by the keyboard.
    pub fn set_xkb_config(&self, data: &mut D, xkb_config: XkbConfig<'_>) -> Result<(), Error> {
        let keymap = xkb_config
            .compile_keymap(&self.arc.internal.lock().unwrap().xkb.lock().unwrap().context)
            .map_err(|_| {
                debug!("Loading keymap from XkbConfig failed");
                Error::BadKeymap
            })?;
        self.update_xkb_state(
            data,
            keymap,
            #[cfg(feature = "wayland_frontend")]
            None,
        );
        Ok(())
    }

    /// Access the underlying Xkb state and perform mutable operations on it, like
    /// changing layouts.
    ///
    /// The changes to the state are automatically broadcasted to the focused client on exit.
    pub fn with_xkb_state<F, T>(&self, data: &mut D, mut callback: F) -> T
    where
        F: FnMut(XkbContext<'_>) -> T,
    {
        let (result, new_led_state) = {
            let internal = &mut *self.arc.internal.lock().unwrap();
            let mut mods_changed = false;
            let mut leds_changed = false;
            let state = XkbContext {
                mods_state: &mut internal.mods_state,
                xkb: &mut internal.xkb,
                mods_changed: &mut mods_changed,
                leds_state: &mut internal.led_state,
                leds_changed: &mut leds_changed,
                leds_mapping: &internal.led_mapping,
            };

            let result = callback(state);

            if mods_changed {
                if let Some((focus, _)) = internal.focus.as_mut() {
                    let seat = self.get_seat(data);
                    focus.modifiers(&seat, data, internal.mods_state, SERIAL_COUNTER.next_serial());
                };
            }

            (result, leds_changed.then_some(internal.led_state))
        };

        if let Some(led_state) = new_led_state {
            let seat = self.get_seat(data);
            data.led_state_changed(&seat, led_state)
        }

        result
    }

    /// Get [`KeymapFile`] containing the active keymap, as `XKB_KEYMAP_FORMAT_TEXT_V1`.
    #[cfg(feature = "wayland_frontend")]
    pub fn keymap_file(&self) -> KeymapFile {
        self.arc.keymap.lock().unwrap().clone()
    }

    /// Install a grab on this keyboard
    ///
    /// It replaces the grabs that are active, except for [persistent](KeyboardGrab::persistent)
    /// ones, which are not affected: the new grab sees every event before they do, and what it
    /// forwards through its [`KeyboardInnerHandle`] reaches them next.
    ///
    /// A persistent grab in turn replaces nothing but a grab of its own type, and is passed events
    /// after the other grabs.
    pub fn set_grab<G: KeyboardGrab<D> + 'static>(&self, data: &mut D, grab: G, serial: Serial) {
        let mut stack = self.arc.grab.lock().unwrap();

        let type_id = TypeId::of::<G>();
        let persistent = grab.persistent();
        for mut displaced in stack.take_displaced(serial, type_id, persistent) {
            displaced.handler.unset(data);
        }

        let pending_focus = self.arc.internal.lock().unwrap().pending_focus.clone();
        stack.push(NewGrab {
            serial,
            type_id,
            persistent,
            pending_focus,
            handler: Box::new(grab),
        });
    }

    /// Remove the grabs on this keyboard, resetting it to the default behavior
    ///
    /// [Persistent](KeyboardGrab::persistent) grabs are left in place, use
    /// [`unset_grab_of`](Self::unset_grab_of) to remove one of those.
    pub fn unset_grab(&self, data: &mut D) {
        let removed = self.arc.grab.lock().unwrap().take_where(|e| !e.meta.persistent);
        for mut grab in removed {
            grab.handler.unset(data);
        }
    }

    /// Remove the grab of type `G` from this keyboard, leaving every other grab in place
    ///
    /// Returns whether there was such a grab.
    pub fn unset_grab_of<G: KeyboardGrab<D> + 'static>(&self, data: &mut D) -> bool {
        let type_id = TypeId::of::<G>();
        let removed = self
            .arc
            .grab
            .lock()
            .unwrap()
            .take_where(|e| e.meta.type_id == type_id);
        let found = !removed.is_empty();
        for mut grab in removed {
            grab.handler.unset(data);
        }
        found
    }

    /// Check if this keyboard is currently grabbed with this serial
    pub fn has_grab(&self, serial: Serial) -> bool {
        let stack = self.arc.grab.lock().unwrap();
        stack.entries.iter().any(|e| e.meta.serial == serial)
    }

    /// Check if a grab of type `G` is active on this keyboard
    pub fn has_grab_of<G: KeyboardGrab<D> + 'static>(&self) -> bool {
        let stack = self.arc.grab.lock().unwrap();
        stack.entries.iter().any(|e| e.meta.type_id == TypeId::of::<G>())
    }

    /// Check if this keyboard is currently being grabbed
    ///
    /// [Persistent](KeyboardGrab::persistent) grabs do not count.
    pub fn is_grabbed(&self) -> bool {
        self.arc.grab.lock().unwrap().current().is_some()
    }

    /// Returns the start data for the grab, if any.
    ///
    /// See [`with_grab`](Self::with_grab) for which grab that is when several are active.
    pub fn grab_start_data(&self) -> Option<GrabStartData<D>> {
        self.with_grab(|_, g| g.start_data().clone())
    }

    /// Calls `f` with the active grab, if any.
    ///
    /// If several grabs are active, this is the most recently started one,
    /// [persistent](KeyboardGrab::persistent) grabs aside.
    pub fn with_grab<T>(&self, f: impl FnOnce(Serial, &dyn KeyboardGrab<D>) -> T) -> Option<T> {
        let stack = self.arc.grab.lock().unwrap();
        stack.current().map(|e| f(e.meta.serial, &*e.handler))
    }

    /// Run `f` with a handle that stands above every grab, which is where events enter.
    ///
    /// With `skip_persistent` the event is not shown to the persistent grabs.
    fn with_root<R>(
        &self,
        data: &mut D,
        skip_persistent: bool,
        f: impl FnOnce(&mut D, &mut KeyboardInnerHandle<'_, D>) -> R,
    ) -> R {
        let mut stack = self.arc.grab.lock().unwrap();

        // Discard the grabs that are associated with a surface that is no longer alive
        let dead = stack.take_where(|e| {
            e.handler
                .start_data()
                .focus
                .as_ref()
                .is_some_and(|focus| !focus.alive())
        });
        for mut grab in dead {
            grab.handler.unset(data);
        }

        let seat = self.get_seat(data);
        let mut deferred = Vec::new();
        let ret = {
            let mut root = KeyboardInnerHandle {
                inner: &self.arc.internal,
                seat: &seat,
                position: Position::Root,
                below: &mut stack.entries[..],
                deferred: &mut deferred,
                skip_persistent,
            };
            f(data, &mut root)
        };

        for mut displaced in stack.finish(deferred) {
            displaced.handler.unset(data);
        }
        ret
    }

    /// Handle a keystroke
    ///
    /// All keystrokes from the input backend should be fed _in order_ to this method of the
    /// keyboard handler. It will internally track the state of the keymap.
    ///
    /// The `filter` argument is expected to be a closure which will peek at the generated input
    /// as interpreted by the keymap before it is forwarded to the focused client. If this closure
    /// returns [`FilterResult::Forward`], the input will be sent to the client. If it returns
    /// [`FilterResult::Intercept`], a value can be passed to be returned by the whole function.
    /// This mechanism can be used to implement compositor-level key bindings for example.
    ///
    /// The module [`keysyms`] exposes definitions of all possible keysyms to be compared against.
    /// This includes non-character keysyms, such as XF86 special keys.
    #[instrument(level = "trace", parent = &self.arc.span, skip(self, data, filter))]
    pub fn input<T, F>(
        &self,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        filter: F,
    ) -> Option<T>
    where
        F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> FilterResult<T>,
    {
        self.input_from_source(KeyboardSource::MAIN, data, keycode, state, serial, time, filter)
    }

    /// Like [`KeyboardHandle::input`], but attributes the event to a specific [`KeyboardSource`].
    #[allow(clippy::too_many_arguments)]
    pub fn input_from_source<T, F>(
        &self,
        source: KeyboardSource,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        filter: F,
    ) -> Option<T>
    where
        F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> FilterResult<T>,
    {
        let (filter_result, mods_changed) = self.input_intercept(source, data, keycode, state, filter)?;
        if let FilterResult::Intercept(val) = filter_result {
            trace!("Input was intercepted by filter");
            return Some(val);
        }

        self.input_forward(data, keycode, state, serial, time, mods_changed);
        None
    }

    /// Release every key currently held by `source` (e.g. when a virtual keyboard is destroyed
    /// or a libei connection drops), forwarding the resulting releases to the focused client.
    ///
    /// This is a teardown-only path: the releases are forwarded directly and do not run
    /// the compositor's input filter, so a departing source can't trigger a key binding
    pub fn release_source(&self, data: &mut D, source: KeyboardSource) {
        let (transitioned, mods) = {
            let mut guard = self.arc.internal.lock().unwrap();
            let transitioned = guard.release_source_keys(source);
            (transitioned, guard.mods_state)
        };
        let _ = mods;
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        for keycode in transitioned {
            // modifiers may have changed as a modifier key was released; let input_forward
            // re-derive and send the current state.
            self.input_forward(data, keycode, KeyState::Released, serial, time, true);
        }
    }

    /// Update the state of the keyboard without forwarding the event to the focused client
    ///
    /// Useful in conjunction with [`KeyboardHandle::input_forward`] in case you want
    /// to asynchronously decide if the event should be forwarded to the focused client.
    ///
    /// Prefer using [`KeyboardHandle::input`] or [`KeyboardHandle::input_from_source`] if this
    /// decision can be done synchronously in the `filter` closure.
    ///
    /// `None` return means that the input was absorbed because it was already held/released
    /// beforehand, and must not be passed to [`KeyboardHandle::input_forward`].
    pub fn input_intercept<T, F>(
        &self,
        source: KeyboardSource,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        filter: F,
    ) -> Option<(T, bool)>
    where
        F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> T,
    {
        trace!("Handling keystroke");

        let mut guard = self.arc.internal.lock().unwrap();
        let (mods_changed, leds_changed, is_transition) = guard.key_input(source, keycode, state);
        let led_state = guard.led_state;
        let mods_state = guard.mods_state;
        let xkb = guard.xkb.clone();
        std::mem::drop(guard);

        if leds_changed {
            let seat = self.get_seat(data);
            data.led_state_changed(&seat, led_state);
        }

        // The event was absorbed because another source is holding this keycode: don't
        // double-run the filter (avoids re-triggering shortcuts) and don't forward a duplicate.
        if !is_transition {
            // If is_transition is false, the key hasn't hit xkb, so mods_changed cannot be true.
            debug_assert!(
                !mods_changed,
                "mods cannot change for a key already held/released"
            );
            return None;
        }

        let key_handle = KeysymHandle { xkb: &xkb, keycode };
        trace!(mods_state = ?mods_state, sym = xkb::keysym_get_name(key_handle.modified_sym()), "Calling input filter");
        let filter_result = filter(data, &mods_state, key_handle);

        Some((filter_result, mods_changed))
    }

    /// Forward a key event to the focused client
    ///
    /// Useful in conjunction with [`KeyboardHandle::input_intercept`].
    pub fn input_forward(
        &self,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        mods_changed: bool,
    ) {
        self.forward(data, keycode, state, serial, time, mods_changed, false);
    }

    /// Forward a key event to the focused client, bypassing the [persistent](KeyboardGrab::persistent)
    /// grabs, if any. Other grabs still get to see the event.
    ///
    /// This can be used by compositors to prevent infinite loops when a client
    /// with a grab (e.g., fcitx) forwards a key through its own virtual keyboard, which
    /// can be tracked with `InputMethodHandle::keyboard_grab_client`.
    ///
    /// Like [`KeyboardHandle::input_forward`], this doesn't update the xkb state, and
    /// `mods_changed` only controls whether a `modifiers` event is sent along with the
    /// key. While a grab is active the focus doesn't receive modifier updates (they go
    /// to the grab), so the compositor has no way of knowing if the client's modifiers
    /// are stale, and it's safe to pass `true` in this case, since a redundant
    /// `modifiers` event is harmless.
    pub fn input_forward_bypassing_grab(
        &self,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        mods_changed: bool,
    ) {
        self.forward(data, keycode, state, serial, time, mods_changed, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn forward(
        &self,
        data: &mut D,
        keycode: Keycode,
        state: KeyState,
        serial: Serial,
        time: InputTime,
        mods_changed: bool,
        bypass_grab: bool,
    ) {
        self.with_root(data, bypass_grab, |data, handle| {
            let mut inner = handle.inner.lock().unwrap();
            let has_focus = inner.focus.is_some();

            match state {
                KeyState::Pressed => {
                    inner.forwarded_pressed_keys.insert(keycode);
                }
                KeyState::Released => {
                    inner.forwarded_pressed_keys.remove(&keycode);
                    inner.delivered_pressed_keys.remove(&keycode);
                }
            };

            // forward to client if no keybinding is triggered.
            // Modifiers are only sent when the shared seat state actually changed; the client
            // resolves the following key event against them, so they must precede the key (handled
            // in `KeyboardInnerHandle::input`).
            let mods = inner.mods_state;
            let modifiers = mods_changed.then_some(mods);
            drop(inner);
            handle.input(data, keycode, state, modifiers, serial, time);

            if has_focus {
                trace!("Input forwarded to client");
            } else {
                trace!("No client currently focused");
            }
        });
    }

    /// Handle a compositor-side key repeat
    ///
    /// Works like [`KeyboardHandle::input`], but does not change the keyboard state.
    /// Does nothing unless [`KeyboardHandle::set_compositor_side_repeat`] is enabled.
    /// The repeat is forwarded to the focused client via [`KeyboardTarget::key_repeat`].
    ///
    /// Usually called from the callback passed to [`repeat::KeyRepeat::key_event`].
    #[instrument(level = "trace", parent = &self.arc.span, skip(self, data, filter))]
    pub fn input_repeat<T, F>(
        &self,
        data: &mut D,
        keycode: Keycode,
        serial: Serial,
        time: InputTime,
        filter: F,
    ) -> Option<T>
    where
        F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> FilterResult<T>,
    {
        trace!("Handling key repeat");

        let guard = self.arc.internal.lock().unwrap();
        if !guard.compositor_side_repeat {
            tracing::warn!("Key repeat ignored, compositor-side repeat is not enabled on this keyboard");
            return None;
        }

        if !guard.pressed_keys.contains(&keycode) {
            debug!(?keycode, "Key repeat ignored, the key is not pressed");
            return None;
        }
        let mods_state = guard.mods_state;
        let xkb = guard.xkb.clone();
        std::mem::drop(guard);

        let key_handle = KeysymHandle { xkb: &xkb, keycode };
        if let FilterResult::Intercept(val) = filter(data, &mods_state, key_handle) {
            trace!("Key repeat was intercepted by filter");
            return Some(val);
        }

        self.with_root(data, false, |data, handle| {
            handle.input_repeat(data, keycode, serial, time);
        });
        None
    }

    /// Set the current focus of this keyboard
    ///
    /// If the new focus is different from the previous one, any previous focus
    /// will be sent a [`wl_keyboard::Event::Leave`](wayland_server::protocol::wl_keyboard::Event::Leave)
    /// event, and if the new focus is not `None`,
    /// a [`wl_keyboard::Event::Enter`](wayland_server::protocol::wl_keyboard::Event::Enter) event will be sent.
    #[instrument(level = "debug", parent = &self.arc.span, skip(self, data, focus), fields(focus = focus.is_some()))]
    pub fn set_focus(&self, data: &mut D, focus: Option<<D as SeatHandler>::KeyboardFocus>, serial: Serial) {
        self.with_root(data, false, |data, handle| {
            handle.inner.lock().unwrap().pending_focus.clone_from(&focus);
            handle.set_focus(data, focus, serial);
        });
    }

    /// Return the key codes of the currently pressed keys.
    pub fn pressed_keys(&self) -> HashSet<Keycode> {
        let guard = self.arc.internal.lock().unwrap();
        guard.pressed_keys.clone()
    }

    /// Iterate over the keysyms of the currently pressed keys.
    pub fn with_pressed_keysyms<F, R>(&self, f: F) -> R
    where
        F: FnOnce(Vec<KeysymHandle<'_>>) -> R,
        R: 'static,
    {
        let guard = self.arc.internal.lock().unwrap();
        {
            let handles = guard
                .pressed_keys
                .iter()
                .map(|keycode| KeysymHandle {
                    xkb: &guard.xkb,
                    keycode: *keycode,
                })
                .collect::<Vec<_>>();
            f(handles)
        }
    }

    /// Get the current modifiers state.
    pub fn modifier_state(&self) -> ModifiersState {
        self.arc.internal.lock().unwrap().mods_state
    }

    /// Find a keycode that produces `keysym` at *any* shift level of the currently active
    /// layout, if any.
    ///
    /// Intended for injecting a keysym as a real key through the shared seat *while modifiers are
    /// held* (e.g. a libei `ei_text.keysym` `c` arriving while Ctrl is down, or an uppercase `Y` while
    /// Super is down)
    pub fn keycode_for_keysym(&self, keysym: Keysym) -> Option<Keycode> {
        let guard = self.arc.internal.lock().unwrap();
        let xkb = guard.xkb.lock().unwrap();
        let layout = xkb.state.serialize_layout(XKB_STATE_LAYOUT_EFFECTIVE);
        (xkb.keymap.min_keycode().raw()..=xkb.keymap.max_keycode().raw())
            .map(Keycode::new)
            .find(|&keycode| {
                (0..xkb.keymap.num_levels_for_key(keycode, layout)).any(|level| {
                    xkb.keymap
                        .key_get_syms_by_level(keycode, layout, level)
                        .contains(&keysym)
                })
            })
    }

    /// Set the modifiers state.
    ///
    /// Note that the round-trip from XKB state to serialized form and back to XKB state is lossy,
    /// as documented in [`xkb::State::update_mask`].
    pub fn set_modifier_state(&self, mods_state: ModifiersState) -> u32 {
        let internal = &mut self.arc.internal.lock().unwrap();

        let (leds_changed, led_state, modifiers_changed, serialized) = {
            let state = &mut internal.xkb.lock().unwrap().state;

            let serialized = mods_state.serialize_back(state);

            let modifiers_changed = state.update_mask(
                serialized.depressed,
                serialized.latched,
                serialized.locked,
                serialized.layout_effective & xkb::STATE_LAYOUT_DEPRESSED,
                serialized.layout_effective & xkb::STATE_LAYOUT_LATCHED,
                serialized.layout_effective & xkb::STATE_LAYOUT_LOCKED,
            );

            // Return early it nothing changed.
            if modifiers_changed == 0 {
                return 0;
            }

            let led_mapping = &internal.led_mapping;
            let mut led_state = internal.led_state;
            let leds_changed = led_state.update_with(state, led_mapping);

            (leds_changed, led_state, modifiers_changed, serialized)
        };

        internal.mods_state = mods_state;
        internal.mods_state.serialized = serialized;

        if leds_changed {
            internal.led_state = led_state;
        }

        modifiers_changed
    }

    /// Advertises changed modifier state using [`KeyboardTarget::modifiers`].
    ///
    /// Use this with [`KeyboardHandle::set_modifier_state`] when necessary.
    pub fn advertise_modifier_state(&self, data: &mut D) {
        let internal = &mut *self.arc.internal.lock().unwrap();

        if let Some((focus, _)) = internal.focus.as_mut() {
            let seat = self.get_seat(data);
            focus.modifiers(&seat, data, internal.mods_state, SERIAL_COUNTER.next_serial());
        };
    }

    /// Get the current led state
    pub fn led_state(&self) -> LedState {
        self.arc.internal.lock().unwrap().led_state
    }

    /// Check if keyboard has focus
    pub fn is_focused(&self) -> bool {
        self.arc.internal.lock().unwrap().focus.is_some()
    }

    /// The repeat info configured for this keyboard, as `(rate, delay)`
    ///
    /// `rate` is in repeats per second, `delay` in milliseconds.
    pub fn repeat_info(&self) -> (i32, i32) {
        let guard = self.arc.internal.lock().unwrap();
        (guard.repeat_rate, guard.repeat_delay)
    }

    /// Whether the given key should repeat when held, according to the current keymap
    pub fn key_repeats(&self, keycode: Keycode) -> bool {
        let guard = self.arc.internal.lock().unwrap();
        guard.xkb.lock().unwrap().keymap.key_repeats(keycode)
    }

    /// Change the repeat info configured for this keyboard
    #[instrument(parent = &self.arc.span, skip(self))]
    pub fn change_repeat_info(&self, rate: i32, delay: i32) {
        let mut guard = self.arc.internal.lock().unwrap();
        guard.repeat_delay = delay;
        guard.repeat_rate = rate;
        self.send_repeat_info(&guard);
    }

    /// Enable or disable compositor-side key repeat
    ///
    /// Disabled by default
    ///
    /// When enabled the compositor has to drive repeats by calling [`KeyboardHandle::input_repeat`],
    /// for example with [`repeat::KeyRepeat`] helper.
    #[instrument(parent = &self.arc.span, skip(self))]
    pub fn set_compositor_side_repeat(&self, enabled: bool) {
        let mut guard = self.arc.internal.lock().unwrap();
        if guard.compositor_side_repeat == enabled {
            return;
        }
        guard.compositor_side_repeat = enabled;
        self.send_repeat_info(&guard);
    }

    /// Whether compositor-side key repeat is enabled
    pub fn is_compositor_side_repeat_on(&self) -> bool {
        self.arc.internal.lock().unwrap().compositor_side_repeat
    }

    /// Send the current repeat info to all bound `wl_keyboard`s
    fn send_repeat_info(&self, internal: &KbdInternal<D>) {
        #[cfg(feature = "wayland_frontend")]
        for kbd in &*self.arc.known_kbds.lock().unwrap() {
            let Ok(kbd) = kbd.upgrade() else {
                continue;
            };
            if kbd.version() >= 4 {
                kbd.repeat_info(
                    internal.advertised_repeat_rate(kbd.version()),
                    internal.repeat_delay,
                );
            }
        }
        #[cfg(not(feature = "wayland_frontend"))]
        let _ = internal;
    }

    /// Access the [`Serial`] of the last `keyboard_enter` event, if that focus is still active.
    ///
    /// In other words this will return `None` again, once a `keyboard_leave` occurred.
    #[cfg(feature = "wayland_frontend")]
    pub fn last_enter(&self) -> Option<Serial> {
        *self.arc.last_enter.lock().unwrap()
    }

    fn get_seat(&self, data: &mut D) -> Seat<D> {
        let seat_state = data.seat_state();
        seat_state
            .seats
            .iter()
            .find(|seat| seat.get_keyboard().map(|h| &h == self).unwrap_or(false))
            .cloned()
            .unwrap()
    }
}

#[cfg(feature = "wayland_frontend")]
impl<D> KeyboardHandle<D>
where
    D: SeatHandler + 'static,
    <D as SeatHandler>::KeyboardFocus: crate::wayland::seat::WaylandFocus,
{
    /// Inject a batch of keysyms as text into the currently focused client (KWin-style).
    ///
    /// This is a helper/fallback: a compositor should prefer delivering text through the
    /// text-input protocol (`zwp_text_input_v3::commit_string`) when a text-input client is
    /// focused, and fall back to this for clients that aren't (terminals, games, ...).
    ///
    /// Builds a throwaway keymap that binds each keysym to its own spare keycode at base level
    /// (so no modifiers are ever needed), hands that keymap to clients, taps each keycode on the
    /// focused client, then restores the seat keymap. The compositor's own seat xkb state is
    /// **never** touched, so shortcut handling and physical-keyboard state are unaffected.
    /// `modifiers(0)` accompanies the injection keymap so any modifier the seat currently holds
    /// (e.g. a physically-held Shift) doesn't alter the injected characters.
    pub fn inject_text_keysyms(&self, data: &mut D, keysyms: &[Keysym], time: InputTime) {
        const FIRST: u32 = 9;
        let mut keycode_decls = String::new();
        let mut symbol_decls = String::new();
        let mut codes = Vec::with_capacity(keysyms.len());
        for (i, keysym) in keysyms.iter().enumerate() {
            let code = FIRST + i as u32;
            if code > 255 {
                break;
            }
            let name = xkb::keysym_get_name(*keysym);
            if name.is_empty() || name == "NoSymbol" {
                continue;
            }
            keycode_decls.push_str(&format!("    <K{code}> = {code};\n"));
            symbol_decls.push_str(&format!("    key <K{code}> {{ [ {name} ] }};\n"));
            codes.push(Keycode::new(code));
        }
        if codes.is_empty() {
            return;
        }

        let custom = format!(
            "xkb_keymap {{\n\
             xkb_keycodes \"custom\" {{\n    minimum = 8;\n    maximum = 255;\n{keycode_decls}}};\n\
             xkb_types \"(custom)\" {{ include \"complete\" }};\n\
             xkb_compatibility \"custom\" {{ include \"complete\" }};\n\
             xkb_symbols \"custom\" {{\n{symbol_decls}}};\n\
             }};\n"
        );

        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let Some(keymap) = xkb::Keymap::new_from_string(
            &context,
            custom,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        ) else {
            return;
        };
        let xkb = Mutex::new(Xkb {
            state: xkb::State::new(&keymap),
            keymap,
            context,
        });
        let injection_keymap = KeymapFile::new(&xkb.lock().unwrap().keymap);

        let seat = self.get_seat(data);
        let mut guard = self.arc.internal.lock().unwrap();
        if guard.focus.is_none() {
            return;
        }
        let seat_mods = guard.mods_state;

        // Switch the focused client to the injection keymap (with no modifiers), then tap keys.
        {
            let focus = guard.focus.as_mut().map(|(focus, _)| focus);
            self.send_keymap(data, &focus, &injection_keymap, ModifiersState::default());
        }
        for keycode in codes {
            let press = SERIAL_COUNTER.next_serial();
            let release = SERIAL_COUNTER.next_serial();
            if let Some((focus, _)) = guard.focus.as_mut() {
                let handle = KeysymHandle { xkb: &xkb, keycode };
                focus.key(&seat, data, handle, KeyState::Pressed, press, time);
            }
            if let Some((focus, _)) = guard.focus.as_mut() {
                let handle = KeysymHandle { xkb: &xkb, keycode };
                focus.key(&seat, data, handle, KeyState::Released, release, time);
            }
            // We just sent Released, so protocol wise it can no longer be considered as pressed,
            // even tho on the real keyboard nothing happened
            guard.delivered_pressed_keys.remove(&keycode);
        }

        // Restore the seat keymap (and the seat's real modifier state) to the client.
        let seat_keymap = self.arc.keymap.lock().unwrap();
        let focus = guard.focus.as_mut().map(|(focus, _)| focus);
        self.send_keymap(data, &focus, &seat_keymap, seat_mods);
    }
}

impl<D> KeyboardHandle<D>
where
    D: SeatHandler,
    <D as SeatHandler>::KeyboardFocus: Clone,
{
    /// Retrieve the current keyboard focus
    pub fn current_focus(&self) -> Option<<D as SeatHandler>::KeyboardFocus> {
        self.arc
            .internal
            .lock()
            .unwrap()
            .focus
            .clone()
            .map(|(focus, _)| focus)
    }
}

/// This inner handle is accessed from inside a keyboard grab logic
///
/// It stands for everything below the grab it is handed to. [`input`](Self::input),
/// [`input_repeat`](Self::input_repeat) and [`set_focus`](Self::set_focus) pass an event on to
/// the next grab on this keyboard and, below the last of them, send it to the client.
pub struct KeyboardInnerHandle<'a, D: SeatHandler> {
    inner: &'a Mutex<KbdInternal<D>>,
    seat: &'a Seat<D>,
    position: Position<'a, FocusOf<D>>,
    below: &'a mut [GrabEntry<dyn KeyboardGrab<D>, FocusOf<D>>],
    deferred: &'a mut Vec<Deferred<dyn KeyboardGrab<D>, FocusOf<D>>>,
    skip_persistent: bool,
}

/// What an event that is passed on reaches next.
enum Next<'a, D: SeatHandler> {
    Grab(&'a mut dyn KeyboardGrab<D>, KeyboardInnerHandle<'a, D>),
    Default(KeyboardInnerHandle<'a, D>),
    Device,
}

impl<D: SeatHandler> fmt::Debug for KeyboardInnerHandle<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyboardInnerHandle")
            .field("inner", &self.inner)
            .field("seat", &self.seat.arc.name)
            .finish()
    }
}

impl<D: SeatHandler + 'static> KeyboardInnerHandle<'_, D> {
    fn descend(&mut self) -> Next<'_, D> {
        if matches!(self.position, Position::Default) {
            return Next::Device;
        }

        match split_next(&mut *self.below, self.skip_persistent) {
            Some((meta, grab, below)) => Next::Grab(
                grab,
                KeyboardInnerHandle {
                    inner: self.inner,
                    seat: self.seat,
                    position: Position::Grab(meta),
                    below,
                    deferred: &mut *self.deferred,
                    skip_persistent: self.skip_persistent,
                },
            ),
            None => Next::Default(KeyboardInnerHandle {
                inner: self.inner,
                seat: self.seat,
                position: Position::Default,
                below: &mut [],
                deferred: &mut *self.deferred,
                skip_persistent: self.skip_persistent,
            }),
        }
    }

    /// The focus that was last requested from the grab this handle belongs to.
    fn pending_focus(&self) -> FocusOf<D> {
        match &self.position {
            Position::Grab(meta) => meta.pending_focus.clone(),
            _ => self.inner.lock().unwrap().pending_focus.clone(),
        }
    }

    /// Change the grab this handle belongs to to the provided grab
    ///
    /// The new grab takes the place of the current one among the active grabs.
    pub fn set_grab<G: KeyboardGrab<D> + 'static>(
        &mut self,
        handler: &mut dyn KeyboardGrab<D>,
        data: &mut D,
        serial: Serial,
        grab: G,
    ) {
        handler.unset(data);

        let new = NewGrab {
            serial,
            type_id: TypeId::of::<G>(),
            persistent: grab.persistent(),
            pending_focus: self.pending_focus(),
            handler: Box::new(grab) as Box<dyn KeyboardGrab<D>>,
        };
        match &mut self.position {
            Position::Grab(meta) => {
                meta.removed = true;
                self.deferred.push(Deferred::Replace(meta.seq, new));
            }
            Position::Default | Position::Root => self.deferred.push(Deferred::Top(new)),
        }
    }

    /// End the grab this handle belongs to, leaving every other grab in place
    ///
    /// This will also restore the focus of the underlying keyboard if restore_focus
    /// is [`true`]. The grabs below, if any, get to decide on it again.
    pub fn unset_grab(
        &mut self,
        handler: &mut dyn KeyboardGrab<D>,
        data: &mut D,
        serial: Serial,
        restore_focus: bool,
    ) {
        handler.unset(data);
        if let Position::Grab(meta) = &mut self.position {
            meta.removed = true;
        }

        // restore the focus
        if restore_focus {
            let focus = self.pending_focus();
            self.set_focus(data, focus, serial);
        }
    }

    /// Access the current focus of this keyboard
    pub fn current_focus(&self) -> Option<<D as SeatHandler>::KeyboardFocus> {
        self.inner.lock().unwrap().focus.as_ref().map(|f| f.0.clone())
    }

    /// Access the keymap file currently used by this keyboard.
    #[cfg(feature = "wayland_frontend")]
    pub(crate) fn with_keymap_file<R>(&self, f: impl FnOnce(&KeymapFile) -> R) -> R {
        // Only the keyboard's internal state is locked by this handle, not its keymap file.
        let keyboard = self.seat.get_keyboard().unwrap();
        let keymap_file = keyboard.arc.keymap.lock().unwrap();
        f(&keymap_file)
    }

    /// Get the reference to the xkb state.
    ///
    /// This can be used with [`KeysymHandle::new`] to examine how a keycode is modified
    /// by this keyboard's state
    pub fn xkb(&self) -> Arc<Mutex<Xkb>> {
        self.inner.lock().unwrap().xkb.clone()
    }

    /// Get the current modifiers state
    pub fn modifier_state(&self) -> ModifiersState {
        self.inner.lock().unwrap().mods_state
    }

    /// Pass the input on to the grabs below, and finally send it to the focused keyboards
    pub fn input(
        &mut self,
        data: &mut D,
        keycode: Keycode,
        key_state: KeyState,
        modifiers: Option<ModifiersState>,
        serial: Serial,
        time: InputTime,
    ) {
        match self.descend() {
            Next::Grab(grab, mut handle) => {
                return grab.input(data, &mut handle, keycode, key_state, modifiers, serial, time);
            }
            Next::Default(mut handle) => {
                return DefaultGrab.input(data, &mut handle, keycode, key_state, modifiers, serial, time);
            }
            Next::Device => {}
        }

        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;

        let (focus, _) = match inner.focus.as_mut() {
            Some(focus) => focus,
            None => return,
        };

        #[cfg(feature = "wayland_frontend")]
        if let Some(keyboard_handle) = self.seat.get_keyboard() {
            let keymap_file = keyboard_handle.arc.keymap.lock().unwrap();
            let mods = inner.mods_state;
            keyboard_handle.send_keymap(data, &Some(focus), &keymap_file, mods);
        }

        let key = KeysymHandle {
            xkb: &inner.xkb,
            keycode,
        };

        focus.key(self.seat, data, key, key_state, serial, time);
        if let Some(mods) = modifiers {
            focus.modifiers(self.seat, data, mods, serial);
        }

        match key_state {
            KeyState::Pressed => inner.delivered_pressed_keys.insert(keycode),
            KeyState::Released => inner.delivered_pressed_keys.remove(&keycode),
        };
    }

    /// Iterate over the currently pressed keys.
    pub fn with_pressed_keysyms<F, R>(&self, f: F) -> R
    where
        F: FnOnce(Vec<KeysymHandle<'_>>) -> R,
        R: 'static,
    {
        let inner = self.inner.lock().unwrap();

        let xkb = inner.xkb.clone();

        // XXX use another helper function

        let handles = self
            .inner
            .lock()
            .unwrap()
            .pressed_keys
            .iter()
            .map(|code| KeysymHandle {
                keycode: *code,
                xkb: &xkb,
            })
            .collect();

        // Don't hold inner lock across callback
        drop(inner);

        f(handles)
    }

    /// Set the current focus of this keyboard
    ///
    /// If the new focus is different from the previous one, any previous focus
    /// will be sent a [`wl_keyboard::Event::Leave`](wayland_server::protocol::wl_keyboard::Event::Leave)
    /// event, and if the new focus is not `None`,
    /// a [`wl_keyboard::Event::Enter`](wayland_server::protocol::wl_keyboard::Event::Enter) event will be sent.
    ///
    /// The request is passed on to the grabs below first, which may alter or deny it.
    pub fn set_focus(
        &mut self,
        data: &mut D,
        focus: Option<<D as SeatHandler>::KeyboardFocus>,
        serial: Serial,
    ) {
        match self.descend() {
            Next::Grab(grab, mut handle) => {
                if let Position::Grab(meta) = &mut handle.position {
                    meta.pending_focus.clone_from(&focus);
                }
                return grab.set_focus(data, &mut handle, focus, serial);
            }
            Next::Default(mut handle) => return DefaultGrab.set_focus(data, &mut handle, focus, serial),
            Next::Device => {}
        }

        let mut inner = self.inner.lock().unwrap();
        if let Some(focus) = focus {
            let old_focus = inner.focus.replace((focus.clone(), serial));
            match (focus, old_focus) {
                (focus, Some((old_focus, _))) if focus == old_focus => {
                    trace!("Focus unchanged");
                }
                (focus, Some((old_focus, _))) => {
                    trace!("Focus set to new surface");
                    inner.delivered_pressed_keys = inner.forwarded_pressed_keys.clone();
                    let (keys, mods) = inner.focus_enter_state();

                    focus.replace(old_focus, self.seat, data, keys, mods, serial);
                    data.focus_changed(self.seat, Some(&focus));
                }
                (focus, None) => {
                    inner.delivered_pressed_keys = inner.forwarded_pressed_keys.clone();
                    let (keys, mods) = inner.focus_enter_state();

                    focus.enter(self.seat, data, keys, serial);
                    focus.modifiers(self.seat, data, mods, serial);
                    data.focus_changed(self.seat, Some(&focus));
                }
            }
        } else if let Some((old_focus, _)) = inner.focus.take() {
            trace!("Focus unset");
            inner.delivered_pressed_keys.clear();
            old_focus.leave(self.seat, data, serial);
        }
    }
}

impl<D: SeatHandler> KeyboardInnerHandle<'_, D> {
    /// Pass a compositor-side key repeat on to the grabs below, then to the focused keyboards
    pub fn input_repeat(&mut self, data: &mut D, keycode: Keycode, serial: Serial, time: InputTime) {
        match self.descend() {
            Next::Grab(grab, mut handle) => {
                return grab.input_repeat(data, &mut handle, keycode, serial, time);
            }
            Next::Default(mut handle) => {
                return DefaultGrab.input_repeat(data, &mut handle, keycode, serial, time);
            }
            Next::Device => {}
        }

        let inner = self.inner.lock().unwrap();
        let Some((focus, _)) = inner.focus.as_ref() else {
            return;
        };

        // The spec says:
        // The key may only enter the repeated state after entering the pressed state and before entering the released state
        if !inner.delivered_pressed_keys.contains(&keycode) {
            debug!(?keycode, "Key repeat ignored, the key press was not delivered");
            return;
        }

        let key = KeysymHandle {
            xkb: &inner.xkb,
            keycode,
        };
        focus.key_repeat(self.seat, data, key, serial, time);
    }
}

// The default grab, the behavior when no particular grab is in progress
struct DefaultGrab;

impl<D: SeatHandler + 'static> KeyboardGrab<D> for DefaultGrab {
    fn input(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        state: KeyState,
        modifiers: Option<ModifiersState>,
        serial: Serial,
        time: InputTime,
    ) {
        handle.input(data, keycode, state, modifiers, serial, time)
    }

    fn input_repeat(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        serial: Serial,
        time: InputTime,
    ) {
        handle.input_repeat(data, keycode, serial, time)
    }

    fn set_focus(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        focus: Option<<D as SeatHandler>::KeyboardFocus>,
        serial: Serial,
    ) {
        handle.set_focus(data, focus, serial)
    }

    fn start_data(&self) -> &GrabStartData<D> {
        unreachable!()
    }

    fn unset(&mut self, _data: &mut D) {}
}

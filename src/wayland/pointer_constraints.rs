//! Protocol for confining the pointer.
//!
//! This provides a way for the client to request that the pointer is confined to a region or
//! locked in place.
use std::{
    collections::{HashMap, hash_map},
    ops,
    sync::{
        Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use wayland_protocols::wp::pointer_constraints::zv1::server::{
    zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{self, Lifetime, ZwpPointerConstraintsV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::{GlobalId, ObjectId},
    protocol::{wl_region::WlRegion, wl_surface::WlSurface},
};

use super::compositor::{self, RegionAttributes};
use crate::{
    input::{
        SeatHandler,
        pointer::{PointerHandle, PointerRc},
    },
    utils::{Logical, Point},
    wayland::{Dispatch2, GlobalData, GlobalDispatch2, seat::PointerUserData},
};

const VERSION: u32 = 1;

/// Reason for Constraint remove
#[derive(Debug)]
pub enum ConstraintRemove {
    /// Client call destroy
    Destroyed(PointerConstraint),
    /// Compositor pointer leave surface
    PointerLeave(Option<RegionAttributes>),
}

/// Handler for pointer constraints
pub trait PointerConstraintsHandler: SeatHandler {
    /// Pointer lock or confinement constraint created for `pointer` on `surface`
    ///
    /// Use [`with_pointer_constraint`] to access the constraint.
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {}

    /// Pointer constraint removed for `pointer` on `surface`
    ///
    /// Use [`with_pointer_constraint`] to access the constraint.
    fn remove_constraint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _constraint_remove: ConstraintRemove,
    ) {
    }

    /// The client holding a LockedPointer has committed a cursor position hint.
    ///
    /// This is emitted upon a surface commit if the cursor position hint has been updated.
    ///
    /// Use [`with_pointer_constraint`] to access the constraint and check if it is active.
    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: Point<f64, Logical>,
    ) {
    }
}

/// Constraint confining pointer to a region of the surface
#[derive(Debug)]
pub struct ConfinedPointer {
    handle: zwp_confined_pointer_v1::ZwpConfinedPointerV1,
    region: Option<RegionAttributes>,
    pending_region: Option<RegionAttributes>,
    lifetime: WEnum<Lifetime>,
    active: AtomicBool,
}

impl ConfinedPointer {
    /// Region in which to confine the pointer
    pub fn region(&self) -> Option<&RegionAttributes> {
        self.region.as_ref()
    }
}

/// Constraint locking pointer in place
#[derive(Debug)]
pub struct LockedPointer {
    handle: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    region: Option<RegionAttributes>,
    pending_region: Option<RegionAttributes>,
    lifetime: WEnum<Lifetime>,
    cursor_position_hint: Option<Point<f64, Logical>>,
    pending_cursor_position_hint: Option<Point<f64, Logical>>,
    active: AtomicBool,
}

impl LockedPointer {
    /// Region in which to activate the lock
    pub fn region(&self) -> Option<&RegionAttributes> {
        self.region.as_ref()
    }

    /// Position the client is rendering a cursor, if any
    pub fn cursor_position_hint(&self) -> Option<Point<f64, Logical>> {
        self.cursor_position_hint
    }
}

/// A constraint imposed on the pointer instance
#[derive(Debug)]
pub enum PointerConstraint {
    /// Pointer is confined to a region of the surface
    Confined(ConfinedPointer),
    /// Pointer is locked in place
    Locked(LockedPointer),
}

/// A reference to a pointer constraint that can be activated or deactivated.
///
/// The derefs to `[PointerConstraint]`.
#[derive(Debug)]
pub struct PointerConstraintRef<'a, D: SeatHandler + 'static> {
    entry: hash_map::OccupiedEntry<'a, PointerHandle<D>, PointerConstraint>,
}

impl<D: SeatHandler + 'static> ops::Deref for PointerConstraintRef<'_, D> {
    type Target = PointerConstraint;

    fn deref(&self) -> &Self::Target {
        self.entry.get()
    }
}

impl<D: SeatHandler + PointerConstraintsHandler + 'static> PointerConstraintRef<'_, D> {
    /// Send `locked`/`unlocked`
    ///
    /// This is not sent automatically since compositors may have different
    /// policies about when to allow and activate constraints.
    pub fn activate(&self) {
        match self.entry.get() {
            PointerConstraint::Confined(confined) => {
                if !confined.active.swap(true, Ordering::SeqCst) {
                    confined.handle.confined();
                }
            }
            PointerConstraint::Locked(locked) => {
                if !locked.active.swap(true, Ordering::SeqCst) {
                    locked.handle.locked();
                }
            }
        }
    }

    /// Send `unlocked`/`unconfined`
    ///
    /// For oneshot constraints, will destroy the constraint.
    ///
    /// This is sent automatically when the surface loses pointer focus, but
    /// may also be invoked while the surface is focused.
    pub fn deactivate(self) {
        let deactivated = match self.entry.get() {
            PointerConstraint::Confined(confined) => {
                if confined.active.swap(false, Ordering::SeqCst) {
                    confined.handle.unconfined();
                    true
                } else {
                    false
                }
            }
            PointerConstraint::Locked(locked) => {
                if locked.active.swap(false, Ordering::SeqCst) {
                    locked.handle.unlocked();
                    true
                } else {
                    false
                }
            }
        };

        if deactivated && self.lifetime() == WEnum::Value(Lifetime::Oneshot) {
            self.entry.remove_entry();
        }
    }
}

impl PointerConstraint {
    fn locked(
        handle: ZwpLockedPointerV1,
        lifetime: WEnum<Lifetime>,
        region: Option<RegionAttributes>,
    ) -> Self {
        Self::Locked(LockedPointer {
            handle,
            region: region.clone(),
            pending_region: region,
            lifetime,
            cursor_position_hint: None,
            pending_cursor_position_hint: None,
            active: AtomicBool::new(false),
        })
    }

    fn confined(
        handle: ZwpConfinedPointerV1,
        lifetime: WEnum<Lifetime>,
        region: Option<RegionAttributes>,
    ) -> Self {
        Self::Confined(ConfinedPointer {
            handle,
            region: region.clone(),
            pending_region: region,
            lifetime,
            active: AtomicBool::new(false),
        })
    }

    fn id(&self) -> ObjectId {
        match self {
            PointerConstraint::Confined(confined) => confined.handle.id(),
            PointerConstraint::Locked(locked) => locked.handle.id(),
        }
    }

    /// Constraint is active
    pub fn is_active(&self) -> bool {
        match self {
            PointerConstraint::Confined(confined) => &confined.active,
            PointerConstraint::Locked(locked) => &locked.active,
        }
        .load(Ordering::SeqCst)
    }

    /// Region in which to lock or confine the pointer
    pub fn region(&self) -> Option<&RegionAttributes> {
        match self {
            PointerConstraint::Confined(confined) => confined.region(),
            PointerConstraint::Locked(locked) => locked.region(),
        }
    }

    fn lifetime(&self) -> WEnum<Lifetime> {
        match self {
            PointerConstraint::Confined(confined) => confined.lifetime,
            PointerConstraint::Locked(locked) => locked.lifetime,
        }
    }

    /// Commits the pending state of the constraint, and returns the cursor position hint if it has changed.
    fn commit(&mut self) -> Option<Point<f64, Logical>> {
        match self {
            Self::Confined(confined) => {
                confined.region.clone_from(&confined.pending_region);
                None
            }
            Self::Locked(locked) => {
                locked.region.clone_from(&locked.pending_region);
                locked.pending_cursor_position_hint.take().inspect(|hint| {
                    locked.cursor_position_hint = Some(*hint);
                })
            }
        }
    }
}

/// Pointer constraints state.
#[derive(Debug)]
pub struct PointerConstraintsState {
    global: GlobalId,
}

impl PointerConstraintsState {
    /// Create a new pointer constraints global
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwpPointerConstraintsV1, GlobalData>,
        D: Dispatch<ZwpPointerConstraintsV1, GlobalData>,
        D: Dispatch<ZwpConfinedPointerV1, PointerConstraintUserData<D>>,
        D: Dispatch<ZwpLockedPointerV1, PointerConstraintUserData<D>>,
        D: SeatHandler,
        D: 'static,
    {
        let global = display.create_global::<D, ZwpPointerConstraintsV1, _>(VERSION, GlobalData);

        Self { global }
    }

    /// Get the id of ZwpPointerConstraintsV1 global
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

#[doc(hidden)]
#[derive(Debug)]
pub struct PointerConstraintUserData<D: SeatHandler> {
    surface: WlSurface,
    arc: Weak<PointerRc<D>>,
}

struct PointerConstraintData<D: SeatHandler + 'static> {
    constraints: HashMap<PointerHandle<D>, PointerConstraint>,
}

// TODO Public method to get current constraints for surface/seat
/// Get constraint for surface and pointer, if any
pub fn with_pointer_constraint<
    D: SeatHandler + 'static,
    T,
    F: FnOnce(Option<PointerConstraintRef<'_, D>>) -> T,
>(
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    f: F,
) -> T {
    with_constraint_data::<D, _, _>(surface, |data| {
        let constraint = data.and_then(|data| match data.constraints.entry(pointer.clone()) {
            hash_map::Entry::Occupied(entry) => Some(PointerConstraintRef { entry }),
            hash_map::Entry::Vacant(_) => None,
        });
        f(constraint)
    })
}

fn commit_hook<D: SeatHandler + PointerConstraintsHandler + 'static>(
    state: &mut D,
    _dh: &DisplayHandle,
    surface: &WlSurface,
) {
    // `with_constraint_data` locks the pointer constraints,
    // so we collect the hints first into a Vec, then release the mutex
    // and only once the mutex is released, we call the handler method.
    //
    // This is to avoid deadlocks when the handler method might try to access the constraints again.
    // It's not a hypothetical, it bit me while implementing the position hint functionality.
    let position_hints = with_constraint_data::<D, _, _>(surface, |data| {
        let data = data.unwrap();
        data.constraints
            .iter_mut()
            .filter_map(|(pointer, constraint)| constraint.commit().map(|hint| (pointer.clone(), hint)))
            .collect::<Vec<_>>()
    });

    for (pointer, hint) in position_hints {
        state.cursor_position_hint(surface, &pointer, hint);
    }
}

/// Get `PointerConstraintData` associated with a surface, if any.
fn with_constraint_data<
    D: SeatHandler + 'static,
    T,
    F: FnOnce(Option<&mut PointerConstraintData<D>>) -> T,
>(
    surface: &WlSurface,
    f: F,
) -> T {
    compositor::with_states(surface, |states| {
        let data = states.data_map.get::<Mutex<PointerConstraintData<D>>>();
        if let Some(data) = data {
            f(Some(&mut data.lock().unwrap()))
        } else {
            f(None)
        }
    })
}

/// Access the constraint for `(surface, pointer)` only when it matches `constraint_id`.
fn with_matching_constraint<
    D: SeatHandler + 'static,
    T,
    F: FnOnce(hash_map::OccupiedEntry<'_, PointerHandle<D>, PointerConstraint>) -> T,
>(
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    constraint_id: &ObjectId,
    f: F,
) -> Option<T> {
    with_constraint_data::<D, _, _>(surface, |data| match data?.constraints.entry(pointer.clone()) {
        hash_map::Entry::Occupied(entry) if entry.get().id() == *constraint_id => Some(f(entry)),
        _ => None,
    })
}

fn set_region<D: SeatHandler + 'static>(
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    id: &ObjectId,
    region: Option<&WlRegion>,
) {
    with_matching_constraint(surface, pointer, id, |entry| {
        let pending = match entry.into_mut() {
            PointerConstraint::Confined(c) => &mut c.pending_region,
            PointerConstraint::Locked(c) => &mut c.pending_region,
        };
        *pending = region.map(compositor::get_region_attributes);
    });
}

fn set_cursor_position_hint<D: SeatHandler + 'static>(
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    id: &ObjectId,
    hint: Point<f64, Logical>,
) {
    with_matching_constraint(surface, pointer, id, |entry| {
        if let PointerConstraint::Locked(locked) = entry.into_mut() {
            locked.pending_cursor_position_hint = Some(hint);
        }
    });
}

/// Add constraint for surface, or raise protocol error if one exists.
fn add_constraint<D: SeatHandler + PointerConstraintsHandler + 'static>(
    state: &mut D,
    pointer_constraints: &ZwpPointerConstraintsV1,
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    constraint: PointerConstraint,
) {
    let mut data_added = false;
    let mut inserted = false;
    compositor::with_states(surface, |states| {
        data_added = states.data_map.insert_if_missing_threadsafe(|| {
            Mutex::new(PointerConstraintData::<D> {
                constraints: HashMap::new(),
            })
        });
        let data = states.data_map.get::<Mutex<PointerConstraintData<D>>>().unwrap();
        let mut data = data.lock().unwrap();

        if !data.constraints.contains_key(pointer) {
            data.constraints.insert(pointer.clone(), constraint);
            inserted = true;
        }
    });

    if data_added {
        compositor::add_post_commit_hook(surface, commit_hook::<D>);
    }

    if inserted {
        state.new_constraint(surface, pointer);
    } else {
        pointer_constraints.post_error(
            zwp_pointer_constraints_v1::Error::AlreadyConstrained,
            "pointer constraint already exists for surface and seat",
        );
    }
}

fn remove_constraint<D: SeatHandler + PointerConstraintsHandler + 'static>(
    state: &mut D,
    surface: &WlSurface,
    pointer: &PointerHandle<D>,
    constraint_id: &ObjectId,
) {
    if let Some(constraint) =
        with_matching_constraint(surface, pointer, constraint_id, |entry| entry.remove())
    {
        state.remove_constraint(surface, pointer, ConstraintRemove::Destroyed(constraint));
    }
}

impl<D> Dispatch2<ZwpPointerConstraintsV1, D> for GlobalData
where
    D: Dispatch<ZwpConfinedPointerV1, PointerConstraintUserData<D>>,
    D: Dispatch<ZwpLockedPointerV1, PointerConstraintUserData<D>>,
    D: SeatHandler,
    D: PointerConstraintsHandler,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &wayland_server::Client,
        pointer_constraints: &ZwpPointerConstraintsV1,
        request: zwp_pointer_constraints_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        match request {
            zwp_pointer_constraints_v1::Request::LockPointer {
                id,
                surface,
                pointer,
                region,
                lifetime,
            } => {
                let region = region.as_ref().map(compositor::get_region_attributes);
                let arc = pointer.data::<PointerUserData<D>>().unwrap().arc.clone();
                let handle = data_init.init(
                    id,
                    PointerConstraintUserData {
                        surface: surface.clone(),
                        arc: arc.clone(),
                    },
                );
                if let Some(arc) = arc.upgrade() {
                    let pointer = PointerHandle { arc };
                    add_constraint(
                        state,
                        pointer_constraints,
                        &surface,
                        &pointer,
                        PointerConstraint::locked(handle, lifetime, region),
                    );
                }
            }
            zwp_pointer_constraints_v1::Request::ConfinePointer {
                id,
                surface,
                pointer,
                region,
                lifetime,
            } => {
                let region = region.as_ref().map(compositor::get_region_attributes);
                let arc = pointer.data::<PointerUserData<D>>().unwrap().arc.clone();
                let handle = data_init.init(
                    id,
                    PointerConstraintUserData {
                        surface: surface.clone(),
                        arc: arc.clone(),
                    },
                );
                if let Some(arc) = arc.upgrade() {
                    let pointer = PointerHandle { arc };
                    add_constraint(
                        state,
                        pointer_constraints,
                        &surface,
                        &pointer,
                        PointerConstraint::confined(handle, lifetime, region),
                    );
                }
            }
            zwp_pointer_constraints_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<D> GlobalDispatch2<ZwpPointerConstraintsV1, D> for GlobalData
where
    D: Dispatch<ZwpPointerConstraintsV1, GlobalData> + SeatHandler + 'static,
{
    fn bind(
        &self,
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwpPointerConstraintsV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, GlobalData);
    }
}

impl<D> Dispatch2<ZwpConfinedPointerV1, D> for PointerConstraintUserData<D>
where
    D: SeatHandler,
    D: PointerConstraintsHandler,
    D: 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &wayland_server::Client,
        confined_pointer: &ZwpConfinedPointerV1,
        request: zwp_confined_pointer_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        let Some(pointer) = &self.arc.upgrade().map(|arc| PointerHandle { arc }) else {
            return;
        };

        match request {
            zwp_confined_pointer_v1::Request::SetRegion { region } => {
                set_region(&self.surface, pointer, &confined_pointer.id(), region.as_ref());
            }
            zwp_confined_pointer_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }

    fn destroyed(
        &self,
        state: &mut D,
        _client: wayland_server::backend::ClientId,
        resource: &ZwpConfinedPointerV1,
    ) {
        let Some(pointer) = &self.arc.upgrade().map(|arc| PointerHandle { arc }) else {
            return;
        };

        remove_constraint(state, &self.surface, pointer, &resource.id());
    }
}

impl<D> Dispatch2<ZwpLockedPointerV1, D> for PointerConstraintUserData<D>
where
    D: SeatHandler,
    D: PointerConstraintsHandler,
    D: 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &wayland_server::Client,
        locked_pointer: &ZwpLockedPointerV1,
        request: zwp_locked_pointer_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        let Some(pointer) = &self.arc.upgrade().map(|arc| PointerHandle { arc }) else {
            return;
        };

        match request {
            zwp_locked_pointer_v1::Request::SetCursorPositionHint { surface_x, surface_y } => {
                set_cursor_position_hint(
                    &self.surface,
                    pointer,
                    &locked_pointer.id(),
                    (surface_x, surface_y).into(),
                );
            }
            zwp_locked_pointer_v1::Request::SetRegion { region } => {
                set_region(&self.surface, pointer, &locked_pointer.id(), region.as_ref());
            }
            zwp_locked_pointer_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }

    fn destroyed(
        &self,
        state: &mut D,
        _client: wayland_server::backend::ClientId,
        resource: &ZwpLockedPointerV1,
    ) {
        let Some(pointer) = &self.arc.upgrade().map(|arc| PointerHandle { arc }) else {
            return;
        };

        remove_constraint(state, &self.surface, pointer, &resource.id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::SeatState;
    use DisconnectReason::ProtocolError;
    use compositor::{CompositorClientState, CompositorHandler, CompositorState, SurfaceUserData};
    use std::{os::unix::net::UnixStream, sync::Arc};
    use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
    use zwp_pointer_constraints_v1::Error::AlreadyConstrained;

    #[derive(Default)]
    struct TestClientData {
        compositor: CompositorClientState,
        on_disconnect: Mutex<Option<(WlSurface, PointerHandle<TestState>)>>,
        disconnect_check: Mutex<Option<(bool, bool)>>,
    }

    impl ClientData for TestClientData {
        fn disconnected(&self, _: ClientId, reason: DisconnectReason) {
            if let Some((surface, pointer)) = self.on_disconnect.lock().unwrap().take() {
                let unlocked = surface
                    .data::<SurfaceUserData>()
                    .unwrap()
                    .inner
                    .try_lock()
                    .is_ok();
                if unlocked {
                    with_pointer_constraint(&surface, &pointer, |_| ());
                }
                let matched = matches!(reason, ProtocolError(e) if e.code == AlreadyConstrained as u32);
                *self.disconnect_check.lock().unwrap() = Some((unlocked, matched));
            }
        }
    }

    struct TestState {
        compositor: CompositorState,
        seat: SeatState<Self>,
        new_constraints: usize,
        destroyed: Vec<ObjectId>,
        manager: ZwpPointerConstraintsV1,
        surface: WlSurface,
        pointer: PointerHandle<Self>,
    }

    impl CompositorHandler for TestState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<TestClientData>().unwrap().compositor
        }
        fn commit(&mut self, _: &WlSurface) {}
    }
    impl SeatHandler for TestState {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;
        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat
        }
    }
    impl PointerConstraintsHandler for TestState {
        fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
            assert!(
                surface
                    .data::<SurfaceUserData>()
                    .unwrap()
                    .inner
                    .try_lock()
                    .is_ok()
            );
            assert!(with_pointer_constraint(surface, pointer, |c| c.is_some()));
            self.new_constraints += 1;
        }
        fn remove_constraint(&mut self, _: &WlSurface, _: &PointerHandle<Self>, reason: ConstraintRemove) {
            if let ConstraintRemove::Destroyed(c) = reason {
                self.destroyed.push(c.id());
            }
        }
    }
    crate::delegate_dispatch2!(TestState);

    impl TestState {
        fn with_client(test: impl FnOnce(&mut Self, &Client, &mut DisplayHandle, &UnixStream)) {
            let mut display = wayland_server::Display::new().unwrap();
            let mut dh = display.handle();
            let (server, peer) = UnixStream::pair().unwrap();
            let data = Arc::new(TestClientData::default());
            let client = dh.insert_client(server, data).unwrap();
            let mut state = Self {
                compositor: CompositorState::new::<Self>(&dh),
                seat: SeatState::new(),
                new_constraints: 0,
                destroyed: Vec::new(),
                manager: client.create_resource::<_, _, Self>(&dh, 1, GlobalData).unwrap(),
                surface: SurfaceUserData::test_surface::<Self>(&client, &dh),
                pointer: PointerHandle::new(),
            };
            test(&mut state, &client, &mut dh, &peer);
            drop(peer);
            display.dispatch_clients(&mut state).unwrap();
        }

        fn add(&mut self, client: &Client, dh: &DisplayHandle, locked: bool) -> ObjectId {
            let surface = self.surface.clone();
            let arc = Arc::downgrade(&self.pointer.arc);
            let data = PointerConstraintUserData { surface, arc };
            let lifetime = WEnum::Value(Lifetime::Oneshot);
            let region = Some(RegionAttributes::default());
            let constraint = if locked {
                let lock = client.create_resource::<_, _, Self>(dh, 1, data).unwrap();
                PointerConstraint::locked(lock, lifetime, region)
            } else {
                let confine = client.create_resource::<_, _, Self>(dh, 1, data).unwrap();
                PointerConstraint::confined(confine, lifetime, region)
            };
            let id = constraint.id();
            let (surface, pointer) = (&self.surface.clone(), &self.pointer.clone());
            add_constraint(self, &self.manager.clone(), surface, pointer, constraint);
            id
        }
    }

    #[test]
    fn defunct_oneshot_leaves_replacement_untouched() {
        for (old_locked, new_locked) in [(true, true), (false, false), (false, true), (true, false)] {
            TestState::with_client(|state, client, dh, _| {
                let backend = dh.backend_handle();
                let (surface, pointer) = (&state.surface.clone(), &state.pointer.clone());
                let stale = state.add(client, dh, old_locked);
                with_pointer_constraint(surface, pointer, |c| {
                    let c = c.unwrap();
                    c.activate();
                    c.deactivate();
                });
                let live = state.add(client, dh, new_locked);
                for (id, locked) in [(&stale, old_locked), (&live, new_locked)] {
                    set_region(surface, pointer, id, None);
                    let hint = (5., 6.).into();
                    if locked {
                        set_cursor_position_hint(surface, pointer, id, hint);
                    }
                    commit_hook(state, dh, surface);
                    with_pointer_constraint(surface, pointer, |c| {
                        let c = c.unwrap();
                        assert_eq!(c.id(), live);
                        assert_eq!(c.region().is_none(), *id == live);
                        if let PointerConstraint::Locked(lock) = &*c {
                            assert_eq!(lock.cursor_position_hint(), (*id == live).then_some(hint));
                        }
                    });
                    let resource = backend.get_object_data(id.clone()).unwrap();
                    resource.destroyed(&backend, state, client.id(), id.clone());
                    assert_eq!(state.destroyed.len(), usize::from(*id == live));
                }
                assert_eq!(state.destroyed, [live]);
                assert!(with_pointer_constraint(surface, pointer, |c| c.is_none()));
            });
        }
    }

    #[test]
    fn duplicate_preserves_original_and_posts_error_after_unlocking() {
        TestState::with_client(|state, client, dh, peer| {
            let id = state.add(client, dh, true);
            assert_eq!(state.new_constraints, 1);
            let data = client.get_data::<TestClientData>().unwrap();
            *data.on_disconnect.lock().unwrap() = Some((state.surface.clone(), state.pointer.clone()));
            state.add(client, dh, false);
            assert_eq!(state.new_constraints, 1);
            dh.flush_clients().unwrap();
            // The protocol error is the only event sent to this client.
            assert!(rustix::io::ioctl_fionread(peer).unwrap() > 0);
            if let Some((unlocked, matched)) = *data.disconnect_check.lock().unwrap() {
                assert!(unlocked, "surface mutex held during post_error");
                assert!(matched, "expected AlreadyConstrained protocol error");
            }
            let live = with_pointer_constraint(&state.surface, &state.pointer, |c| c.unwrap().id());
            assert_eq!(live, id);
        });
    }
}

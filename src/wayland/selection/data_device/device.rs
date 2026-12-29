use std::cell::RefCell;

use tracing::debug;
use wayland_server::{
    Client, DataInit, DisplayHandle, Resource,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_seat::WlSeat,
    },
};

use crate::{
    input::{Seat, SeatHandler, dnd::DndFocus},
    utils::Serial,
    wayland::{
        Dispatch2, compositor,
        seat::WaylandFocus,
        selection::{
            SelectionTarget,
            device::SelectionDevice,
            offer::OfferReplySource,
            seat_data::SeatData,
            source::{SelectionSource, SelectionSourceProvider},
        },
    },
};

use super::{DataDeviceHandler, GrabType};

/// WlSurface role of drag and drop icon
pub const DND_ICON_ROLE: &str = "dnd_icon";

#[doc(hidden)]
#[derive(Debug)]
pub struct DataDeviceUserData {
    pub(crate) wl_seat: WlSeat,
}

impl<D> Dispatch2<WlDataDevice, D> for DataDeviceUserData
where
    D: DataDeviceHandler,
    D: SeatHandler,
    <D as SeatHandler>::PointerFocus: DndFocus<D>,
    <D as SeatHandler>::TouchFocus: DndFocus<D>,
    <D as SeatHandler>::KeyboardFocus: WaylandFocus,
    D: 'static,
{
    fn request(
        &self,
        handler: &mut D,
        client: &Client,
        resource: &WlDataDevice,
        request: wl_data_device::Request,
        dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let seat = match Seat::<D>::from_resource(&self.wl_seat) {
            Some(seat) => seat,
            None => return,
        };

        match request {
            wl_data_device::Request::StartDrag {
                source,
                origin,
                icon,
                serial,
            } => {
                // NOTE: While protocol states that selection shouldn't be used more than once,
                // no-one enforces it, thus we have clients around that do so and crashing them
                // doesn't worth it at this point.
                if let Some(source) = source.as_ref() {
                    handler
                        .data_device_state()
                        .used_sources
                        .insert(source.clone(), self.wl_seat.clone());
                }

                let serial = Serial::from(serial);
                if let Some(pointer) = seat.get_pointer() {
                    if pointer.has_grab(serial) {
                        if let Some(ref icon) = icon {
                            if compositor::give_role(icon, DND_ICON_ROLE).is_err() {
                                resource.post_error(
                                    wl_data_device::Error::Role,
                                    "Given surface already has an other role",
                                );
                                return;
                            }
                        }
                        // The StartDrag is in response to a pointer implicit grab, all is good
                        if let Some(source) = source {
                            handler.dnd_requested(
                                source,
                                icon.clone(),
                                seat.clone(),
                                serial,
                                GrabType::Pointer,
                            );
                        } else {
                            handler.dnd_requested(
                                origin,
                                icon.clone(),
                                seat.clone(),
                                serial,
                                GrabType::Pointer,
                            );
                        }

                        return;
                    }
                }
                if let Some(touch) = seat.get_touch() {
                    if touch.has_grab(serial) {
                        if let Some(ref icon) = icon {
                            if compositor::give_role(icon, DND_ICON_ROLE).is_err() {
                                resource.post_error(
                                    wl_data_device::Error::Role,
                                    "Given surface already has an other role",
                                );
                                return;
                            }
                        }
                        // The StartDrag is in response to a touch implicit grab, all is good
                        if let Some(source) = source {
                            handler.dnd_requested(
                                source,
                                icon.clone(),
                                seat.clone(),
                                serial,
                                GrabType::Touch,
                            );
                        } else {
                            handler.dnd_requested(
                                origin,
                                icon.clone(),
                                seat.clone(),
                                serial,
                                GrabType::Touch,
                            );
                        }
                        return;
                    }
                }
                debug!(serial = ?serial, client = ?client, "denying drag from client without implicit grab");
            }
            wl_data_device::Request::SetSelection { source, .. } => {
                let seat_data = match seat.get_keyboard() {
                    Some(keyboard) if keyboard.client_of_object_has_focus(&resource.id()) => seat
                        .user_data()
                        .get::<RefCell<SeatData<D::SelectionUserData>>>()
                        .unwrap(),
                    _ => {
                        debug!(
                            client = ?client,
                            "denying setting selection by a non-focused client"
                        );
                        // Tell the client its source was not accepted, otherwise it assumes it
                        // owns the selection. A reused source may still be the live selection.
                        if let Some(source) = source
                            .as_ref()
                            .filter(|source| !handler.data_device_state().used_sources.contains_key(*source))
                        {
                            source.cancelled();
                        }
                        return;
                    }
                };

                // NOTE: While protocol states that selection shouldn't be used more than once,
                // no-one enforces it, thus we have clients around that do so and crashing them
                // doesn't worth it at this point.
                if let Some(source) = source.as_ref() {
                    handler
                        .data_device_state()
                        .used_sources
                        .insert(source.clone(), self.wl_seat.clone());
                }

                let source = source.map(SelectionSourceProvider::DataDevice);

                handler.new_selection(
                    SelectionTarget::Clipboard,
                    source.clone().map(|provider| SelectionSource { provider }),
                    seat.clone(),
                );

                // The client has kbd focus, it can set the selection
                seat_data
                    .borrow_mut()
                    .set_clipboard_selection::<D>(dh, source.map(OfferReplySource::Client));
            }
            wl_data_device::Request::Release => seat
                .user_data()
                .get::<RefCell<SeatData<D::SelectionUserData>>>()
                .unwrap()
                .borrow_mut()
                .retain_devices(|ndd| match ndd {
                    SelectionDevice::DataDevice(ndd) => ndd != resource,
                    _ => true,
                }),

            _ => unreachable!(),
        }
    }

    fn destroyed(&self, _state: &mut D, _client: wayland_server::backend::ClientId, resource: &WlDataDevice) {
        if let Some(seat) = Seat::<D>::from_resource(&self.wl_seat) {
            if let Some(seat_data) = seat.user_data().get::<RefCell<SeatData<D::SelectionUserData>>>() {
                seat_data.borrow_mut().retain_devices(|ndd| match ndd {
                    SelectionDevice::DataDevice(ndd) => ndd != resource,
                    _ => true,
                });
            }
        }
    }
}

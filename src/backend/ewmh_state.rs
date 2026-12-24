//! EWMH message decoding shared by native X11 transports and the Wayland XWM.
use super::api::{BackendEvent, EwmhSourceIndication, MaximizeAxes, NetWmAction, NetWmState};
use super::common_define::WindowId;

/// A pager selects one configured tag on the selected monitor. Reject an
/// out-of-range index before shifting so it cannot wrap onto another tag.
pub(crate) fn desktop_activation(index: u32, total: u32) -> Option<BackendEvent> {
    if index >= total {
        return None;
    }
    Some(BackendEvent::WorkspaceActivate {
        monitor: None,
        tag_mask: 1u32.checked_shl(index)?,
    })
}

#[derive(Clone, Copy)]
pub struct NetWmStateAtoms<A> {
    pub fullscreen: A,
    pub maximized_vert: A,
    pub maximized_horz: A,
    pub hidden: A,
    pub above: A,
    pub below: A,
    pub demands_attention: A,
    pub sticky: A,
    pub skip_taskbar: A,
    pub skip_pager: A,
}

pub fn net_wm_state_from_atom<A: Copy + Eq>(
    atom: A,
    atoms: NetWmStateAtoms<A>,
) -> Option<NetWmState> {
    Some(if atom == atoms.fullscreen {
        NetWmState::Fullscreen
    } else if atom == atoms.maximized_vert {
        NetWmState::MaximizedVert
    } else if atom == atoms.maximized_horz {
        NetWmState::MaximizedHorz
    } else if atom == atoms.hidden {
        NetWmState::Hidden
    } else if atom == atoms.above {
        NetWmState::Above
    } else if atom == atoms.below {
        NetWmState::Below
    } else if atom == atoms.demands_attention {
        NetWmState::DemandsAttention
    } else if atom == atoms.sticky {
        NetWmState::Sticky
    } else if atom == atoms.skip_taskbar {
        NetWmState::SkipTaskbar
    } else if atom == atoms.skip_pager {
        NetWmState::SkipPager
    } else {
        return None;
    })
}

pub fn net_wm_action_from_raw(action: u32) -> Option<NetWmAction> {
    match action {
        0 => Some(NetWmAction::Remove),
        1 => Some(NetWmAction::Add),
        2 => Some(NetWmAction::Toggle),
        _ => None,
    }
}

/// One `_NET_WM_STATE` ClientMessage -> policy events in message order. Decoded
/// MaximizedVert/MaximizedHorz atoms merge into ONE
/// `BackendEvent::WindowMaximizeRequest { window, action, axes, source }`
/// placed where the first maximize atom appeared; every other decoded atom
/// becomes a `WindowStateRequest`. Zero, unknown and repeated atoms are
/// skipped. An empty result keeps the transports' generic ClientMessage
/// fallback. `source` is the EWMH `data[3]` indication and applies only to
/// the coalesced maximize event.
pub fn expand_net_wm_state_requests<F>(
    window: WindowId,
    action: NetWmAction,
    first: u32,
    second: u32,
    source: EwmhSourceIndication,
    mut decode_state: F,
) -> Vec<BackendEvent>
where
    F: FnMut(u32) -> Option<NetWmState>,
{
    // Pagers and toolkits maximize by naming both axes in one message. Two
    // per-axis events would run two policy transactions, and a Toggle would
    // flip each axis on its own (vert on, horz off when only one was set),
    // so the axes of one message travel together.
    let mut events = Vec::with_capacity(2);
    let mut axes = MaximizeAxes::NONE;
    let mut maximize_index = None;
    for (index, atom) in [first, second].into_iter().enumerate() {
        // A repeated atom names the same state twice; acting on it twice
        // would make a Toggle cancel itself.
        if atom == 0 || (index == 1 && atom == first) {
            continue;
        }
        let Some(state) = decode_state(atom) else {
            continue;
        };
        if let Some(axis) = MaximizeAxes::from_net_wm_state(state) {
            axes = axes.union(axis);
            maximize_index.get_or_insert(events.len());
        } else {
            events.push(BackendEvent::WindowStateRequest {
                window,
                action,
                state,
            });
        }
    }
    if let Some(index) = maximize_index {
        events.insert(
            index,
            BackendEvent::WindowMaximizeRequest {
                window,
                action,
                axes,
                source,
            },
        );
    }
    events
}

//! Policy-facing size limits for X11, XWayland and xdg toplevels.
use super::api::NormalHints;

/// Largest width or height an X11 `ConfigureWindow` accepts (a CARD16).
///
/// `WM_NORMAL_HINTS` words are client-written INT32s with no server-side
/// validation, and the size-hint consumers (`calculate_constrained_size`,
/// `total_width()`) do plain `i32` arithmetic on them. A hint the server could
/// never satisfy is therefore recorded as absent (`0`, the convention every
/// consumer already uses) instead of being carried as `i32::MAX` into a
/// subtraction that overflows or a `ConfigureWindow` the server rejects.
const MAX_NORMAL_HINT_DIMENSION: u32 = u16::MAX as u32;

/// Widest aspect band a hint may ask for, as `w/h` and `h/w`. Real clients
/// stay within a few to one; the bound exists so `h * aspect` for any
/// displayable `h` stays far inside `i32` instead of saturating to `i32::MAX`
/// when a client writes a ratio like `0xFFFF_FFFF : 1`.
const MAX_NORMAL_HINT_ASPECT: f32 = 256.0;

/// One `WM_NORMAL_HINTS` dimension word, or `0` (absent) when it exceeds what
/// the X server could ever configure. Negative INT32s arrive as words above
/// `i32::MAX` and land in the same bucket.
fn bounded_normal_hint_dimension(word: u32) -> i32 {
    if word > MAX_NORMAL_HINT_DIMENSION {
        0
    } else {
        word as i32
    }
}

/// The `PAspect` pair, or `(0.0, 0.0)` (absent) unless both ratios are
/// well-formed and inside the sane band. The two are only ever applied
/// together, so a bad half disables the pair the same way a zero denominator
/// always has.
///
/// Dropping both when only one is out of band looks lossy — a client asking
/// "never narrower than 4:3, no practical maximum" appears to lose its
/// minimum too — but the only consumer is the WM's aspect-ratio constraint,
/// whose gate is `min_aspect > 0.0 && max_aspect > 0.0`. A surviving half
/// would be read by nobody, while making `0.0` mean "absent" in one field and
/// "the pair is half-present" in the other. Keeping the halves independent is
/// therefore a change to that gate, not to this parser: this side is pinned
/// by `a_half_aspect_pair_is_recorded_absent`, and the gate that makes it
/// harmless by `a_half_aspect_pair_constrains_nothing` beside the consumer.
fn bounded_normal_hint_aspects(
    min_num: u32,
    min_den: u32,
    max_num: u32,
    max_den: u32,
) -> (f32, f32) {
    fn ratio(num: u32, den: u32) -> Option<f32> {
        if num == 0 || den == 0 {
            return None;
        }
        let value = num as f32 / den as f32;
        (1.0 / MAX_NORMAL_HINT_ASPECT..=MAX_NORMAL_HINT_ASPECT)
            .contains(&value)
            .then_some(value)
    }
    match (ratio(min_num, min_den), ratio(max_num, max_den)) {
        (Some(min_aspect), Some(max_aspect)) => (min_aspect, max_aspect),
        _ => (0.0, 0.0),
    }
}

impl NormalHints {
    /// Convert the optional protocol fields once, before WM geometry arithmetic.
    /// ICCCM uses the minimum as the base when just one is supplied and vice versa.
    pub(crate) fn from_constraints(
        min: Option<(u32, u32)>,
        max: Option<(u32, u32)>,
        base: Option<(u32, u32)>,
        increment: Option<(u32, u32)>,
        aspect: Option<[u32; 4]>,
    ) -> Self {
        let dimensions = |pair: Option<(u32, u32)>| {
            let (w, h) = pair.unwrap_or_default();
            (
                bounded_normal_hint_dimension(w),
                bounded_normal_hint_dimension(h),
            )
        };
        let (base_w, base_h) = dimensions(base.or(min));
        let (min_w, min_h) = dimensions(min.or(base));
        let (max_w, max_h) = dimensions(max);
        let (inc_w, inc_h) = dimensions(increment);
        let (min_aspect, max_aspect) = aspect
            .map(|[a, b, c, d]| bounded_normal_hint_aspects(a, b, c, d))
            .unwrap_or_default();
        Self {
            base_w,
            base_h,
            inc_w,
            inc_h,
            max_w,
            max_h,
            min_w,
            min_h,
            min_aspect,
            max_aspect,
        }
    }
}

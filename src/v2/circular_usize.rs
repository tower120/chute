/// [`usize`] for circular arithmetic (RFC 1982).
#[derive(Default, Clone, Copy, Debug)]
pub struct CircularUsize(usize);

impl CircularUsize{
    #[inline]
    pub const fn inc(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    /// Distance strictly forward from `self` to `next`.
    /// For example, from `usize::MAX - 1` to `2`, distance is `4`.
    /// Work on all circle `0..=usize::MAX`.
    #[inline]
    pub const fn forward_distance_to(self, next: Self) -> usize {
        next.0.wrapping_sub(self.0)
    }

    /// How much `self` ahead (+), or behind (-) other by RFC 1982.
    #[inline]
    pub const fn signed_dist_from(self, other: Self) -> isize {
        self.0.wrapping_sub(other.0) as isize
    }

    /// true - if self BEFORE other
    #[inline]
    pub const fn precedes(self, other: Self) -> bool {
        self.signed_dist_from(other) < 0
    }
}
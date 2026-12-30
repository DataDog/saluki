// The numeric values, in one place. An `as` cast can't read them from the enum, because `Other` carries data.
const NO_PRIORITY: i32 = -128;
const USER_DROP: i32 = -1;
const AUTO_DROP: i32 = 0;
const AUTO_KEEP: i32 = 1;
const USER_KEEP: i32 = 2;

/// A sampling decision from a tracer or sampler.
///
/// The priority does not always determine whether a later sampler forwards the trace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(i32)]
pub enum SamplingPriority {
    /// An explicit marker for no sampling decision.
    NoPriority = NO_PRIORITY,
    /// A manual decision to drop.
    UserDrop = USER_DROP,
    /// An automatic decision to drop.
    AutoDrop = AUTO_DROP,
    /// An automatic decision to keep.
    AutoKeep = AUTO_KEEP,
    /// A manual decision to keep.
    UserKeep = USER_KEEP,
    // Prevents other crates from constructing a second form of a named priority, such as `Other { value: 1 }`.
    /// A priority without a named variant.
    #[non_exhaustive]
    Other {
        /// The original priority value.
        value: i32,
    },
}

impl SamplingPriority {
    /// Converts a floating-point span metric to a sampling priority.
    ///
    /// Span metrics carry priorities as floats. This conversion truncates toward zero and maps `NaN` to zero.
    /// Out-of-range values saturate to the nearest `i32` limit, unlike the trace-agent's platform-dependent conversion.
    /// This conversion never panics.
    pub fn from_f64(value: f64) -> Self {
        Self::from(value as i32)
    }

    /// Returns the numeric priority, including unrecognized values unchanged.
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::NoPriority => NO_PRIORITY,
            Self::UserDrop => USER_DROP,
            Self::AutoDrop => AUTO_DROP,
            Self::AutoKeep => AUTO_KEEP,
            Self::UserKeep => USER_KEEP,
            Self::Other { value } => value,
        }
    }

    /// Returns `true` if the priority records an automatic or manual keep decision.
    pub const fn is_keep(self) -> bool {
        matches!(self, Self::AutoKeep | Self::UserKeep)
    }
}

impl From<i32> for SamplingPriority {
    fn from(value: i32) -> Self {
        match value {
            NO_PRIORITY => Self::NoPriority,
            USER_DROP => Self::UserDrop,
            AUTO_DROP => Self::AutoDrop,
            AUTO_KEEP => Self::AutoKeep,
            USER_KEEP => Self::UserKeep,
            value => Self::Other { value },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SamplingPriority;

    #[test]
    fn sampling_priority_from_f64_truncates_and_saturates() {
        for (value, expected) in [
            (1.9, SamplingPriority::AutoKeep),
            (-1.9, SamplingPriority::UserDrop),
            (f64::NAN, SamplingPriority::AutoDrop),
            (f64::from(i32::MAX) + 1.0, SamplingPriority::from(i32::MAX)),
            (f64::from(i32::MIN) - 1.0, SamplingPriority::from(i32::MIN)),
            (f64::INFINITY, SamplingPriority::from(i32::MAX)),
            (f64::NEG_INFINITY, SamplingPriority::from(i32::MIN)),
        ] {
            assert_eq!(SamplingPriority::from_f64(value), expected, "metric {value}");
        }
    }

    #[test]
    fn priorities_round_trip_without_narrowing() {
        let cases = [
            (i32::MIN, SamplingPriority::Other { value: i32::MIN }),
            (-129, SamplingPriority::Other { value: -129 }),
            (-128, SamplingPriority::NoPriority),
            (-127, SamplingPriority::Other { value: -127 }),
            (-5, SamplingPriority::Other { value: -5 }),
            (-2, SamplingPriority::Other { value: -2 }),
            (-1, SamplingPriority::UserDrop),
            (0, SamplingPriority::AutoDrop),
            (1, SamplingPriority::AutoKeep),
            (2, SamplingPriority::UserKeep),
            (3, SamplingPriority::Other { value: 3 }),
            (257, SamplingPriority::Other { value: 257 }),
            (i32::MAX, SamplingPriority::Other { value: i32::MAX }),
        ];
        for (value, expected) in cases {
            let priority = SamplingPriority::from(value);
            assert_eq!(priority, expected);
            assert_eq!(priority.as_i32(), value);
            assert_eq!(priority.is_keep(), matches!(value, 1 | 2), "priority {value}");
        }
    }
}

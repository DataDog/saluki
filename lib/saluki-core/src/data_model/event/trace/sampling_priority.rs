/// A sampling decision from a tracer or sampler.
///
/// The priority does not always determine whether a later sampler forwards the trace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SamplingPriority {
    /// An explicit marker for no sampling decision (`-128`).
    NoPriority,
    /// A manual decision to drop (`-1`).
    UserDrop,
    /// An automatic decision to drop (`0`).
    AutoDrop,
    /// An automatic decision to keep (`1`).
    AutoKeep,
    /// A manual decision to keep (`2`).
    UserKeep,
    // Prevents other crates from constructing a second form of a named priority, such as `Other { value: 1 }`.
    /// A priority without a named variant.
    #[non_exhaustive]
    Other {
        /// The original priority value.
        value: i32,
    },
}

impl SamplingPriority {
    /// Returns the numeric priority, including unrecognized values unchanged.
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::NoPriority => -128,
            Self::UserDrop => -1,
            Self::AutoDrop => 0,
            Self::AutoKeep => 1,
            Self::UserKeep => 2,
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
            -128 => Self::NoPriority,
            -1 => Self::UserDrop,
            0 => Self::AutoDrop,
            1 => Self::AutoKeep,
            2 => Self::UserKeep,
            value => Self::Other { value },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SamplingPriority;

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

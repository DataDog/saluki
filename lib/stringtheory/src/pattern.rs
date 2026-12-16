/// A pattern accepted by [`MetaString::strip_prefix`](crate::MetaString::strip_prefix) and
/// [`MetaString::strip_suffix`](crate::MetaString::strip_suffix).
///
/// This sealed trait supports strings, characters, character arrays and slices, and character predicates. It wraps
/// the standard string methods because Rust's `Pattern` trait cannot be named on stable Rust.
pub trait StringPattern: private::Sealed {
    /// Removes this pattern from the start of `value`.
    #[doc(hidden)]
    fn strip_prefix_of(self, value: &str) -> Option<&str>;

    /// Removes this pattern from the end of `value`.
    #[doc(hidden)]
    fn strip_suffix_of(self, value: &str) -> Option<&str>;
}

mod private {
    pub trait Sealed {}
}

macro_rules! impl_pattern {
    ([$($generics:tt)*] $pattern:ty) => {
        impl<$($generics)*> private::Sealed for $pattern {}

        impl<$($generics)*> StringPattern for $pattern {
            fn strip_prefix_of(self, value: &str) -> Option<&str> {
                value.strip_prefix(self)
            }

            fn strip_suffix_of(self, value: &str) -> Option<&str> {
                value.strip_suffix(self)
            }
        }
    };
}

impl_pattern!([] char);
impl_pattern!(['a] &'a str);
impl_pattern!(['a] &'a String);
impl_pattern!(['a, 'b] &'a &'b str);
impl_pattern!(['a] &'a [char]);
impl_pattern!([const N: usize] [char; N]);
impl_pattern!(['a, const N: usize] &'a [char; N]);

impl<F> private::Sealed for F where F: FnMut(char) -> bool {}

impl<F> StringPattern for F
where
    F: FnMut(char) -> bool,
{
    fn strip_prefix_of(self, value: &str) -> Option<&str> {
        value.strip_prefix(self)
    }

    fn strip_suffix_of(self, value: &str) -> Option<&str> {
        value.strip_suffix(self)
    }
}

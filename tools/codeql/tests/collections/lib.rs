use std::collections::HashMap;

// A full sort is unnecessary when the only use is the minimum.
fn sort_for_minimum(input: &[i32]) -> Option<i32> {
    let mut values = input.to_vec();
    // codeql: sort-for-extremum production
    values.sort_unstable();
    values.first().copied()
}

// Returning the sorted vector requires the complete ordering.
fn sort_for_output(input: &[i32]) -> Vec<i32> {
    let mut values = input.to_vec();
    values.sort_unstable();
    values
}

// Sorting borrowed storage can change state that the caller observes.
fn sort_borrowed(values: &mut Vec<i32>) -> Option<i32> {
    values.sort_unstable();
    values.first().copied()
}

// The condition and body repeat the same lookup without mutation.
fn duplicate_lookup(map: &HashMap<i32, i32>, key: i32) -> Option<i32> {
    // codeql: double-map-lookup production
    if map.contains_key(&key) {
        map.get(&key).copied()
    } else {
        None
    }
}

// The insertion invalidates the first lookup.
fn lookup_after_mutation(map: &mut HashMap<i32, i32>, key: i32) -> Option<i32> {
    if map.contains_key(&key) {
        map.insert(key, 42);
        map.get(&key).copied()
    } else {
        None
    }
}

// Matching method names on a custom type do not imply a map lookup.
struct Custom;
impl Custom {
    fn contains_key(&self, _: &i32) -> bool {
        true
    }
    fn get(&self, _: &i32) -> Option<i32> {
        None
    }
}
fn custom_methods(value: &Custom, key: i32) -> Option<i32> {
    if value.contains_key(&key) {
        value.get(&key)
    } else {
        None
    }
}

mod tests {
    // The report must classify this finding as test code.
    fn sort_for_minimum(input: &[i32]) -> Option<i32> {
        let mut values = input.to_vec();
        // codeql: sort-for-extremum test
        values.sort_unstable();
        values.first().copied()
    }
}

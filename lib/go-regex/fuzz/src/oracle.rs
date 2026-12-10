use std::{ffi::c_char, slice, sync::Once};

extern "C" {
    fn go_regex_eval(
        pat_ptr: *const c_char, pat_len: i32, input_ptr: *const c_char, input_len: i32, repl_ptr: *const c_char,
        repl_len: i32, out_len: *mut i32,
    ) -> *mut c_char;
    fn go_regex_free(ptr: *mut c_char);
    fn go_regex_assert_baseline();
}

pub fn assert_baseline() {
    static CHECK: Once = Once::new();
    // SAFETY: No arguments or pointers cross the FFI boundary for this version check.
    CHECK.call_once(|| unsafe { go_regex_assert_baseline() });
}

pub enum GoEval {
    Err(String),
    Ok {
        is_match: bool,
        first: Option<(i32, i32)>,
        num_subexp: usize,
        subexp_names: Vec<String>,
        matches: Vec<Vec<i32>>,
        replaced: String,
    },
}

pub fn eval_go(pattern: &str, input: &str, replacement: &str) -> GoEval {
    assert_baseline();
    let mut out_len: i32 = 0;
    // SAFETY: `pattern`, `input`, and `replacement` are live UTF-8 slices whose byte lengths fit in `i32`.
    // `out_len` points to a valid, writable `i32` on the stack.
    // `go_regex_eval` reads only the supplied byte ranges and copies them before returning.
    let ptr = unsafe {
        go_regex_eval(
            pattern.as_ptr().cast::<c_char>(),
            i32::try_from(pattern.len()).expect("pattern len fits i32"),
            input.as_ptr().cast::<c_char>(),
            i32::try_from(input.len()).expect("input len fits i32"),
            replacement.as_ptr().cast::<c_char>(),
            i32::try_from(replacement.len()).expect("replacement len fits i32"),
            &mut out_len,
        )
    };
    assert!(!ptr.is_null(), "go_regex_eval returned null");
    // SAFETY: `ptr` is non-null and points to a C-heap buffer of `out_len` initialized bytes that `go_regex_eval`
    // allocates for this call. Nothing mutates or frees `ptr` before `go_regex_free` runs.
    let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), usize::try_from(out_len).expect("out_len >= 0")) };
    let parsed = parse_go_eval(bytes);
    // SAFETY: `go_regex_eval` allocates `ptr` with `C.malloc` and transfers ownership to this caller.
    // `bytes` is no longer live, and this call frees `ptr` exactly once.
    unsafe { go_regex_free(ptr) };
    parsed
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let val = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("u32 slice"));
    *pos += 4;
    val
}

#[allow(clippy::disallowed_methods)]
fn read_string(bytes: &[u8], pos: &mut usize) -> String {
    let len = read_u32(bytes, pos) as usize;
    let s = std::str::from_utf8(&bytes[*pos..*pos + len])
        .expect("Go oracle returns valid UTF-8")
        .to_string();
    *pos += len;
    s
}

fn parse_go_eval(bytes: &[u8]) -> GoEval {
    let status = bytes[0];
    let mut pos = 1;
    if status == 0 {
        let error = read_string(bytes, &mut pos);
        assert_eq!(pos, bytes.len());
        return GoEval::Err(error);
    }
    assert_eq!(status, 1);
    let is_match = match bytes[pos] { 0 => false, 1 => true, _ => panic!("invalid MatchString response") };
    pos += 1;
    let start = read_u32(bytes, &mut pos) as i32;
    let end = read_u32(bytes, &mut pos) as i32;
    let first = match (start, end) {
        (-1, -1) => None,
        (start, end) if start >= 0 && end >= start => Some((start, end)),
        _ => panic!("invalid FindStringIndex response"),
    };
    let num_subexp = read_u32(bytes, &mut pos) as usize;
    let name_count = read_u32(bytes, &mut pos) as usize;
    let mut subexp_names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        subexp_names.push(read_string(bytes, &mut pos));
    }
    let match_count = read_u32(bytes, &mut pos) as usize;
    let mut matches = Vec::with_capacity(match_count);
    for _ in 0..match_count {
        let pair_count = read_u32(bytes, &mut pos) as usize;
        let mut indices = Vec::with_capacity(pair_count);
        for _ in 0..pair_count {
            indices.push(read_u32(bytes, &mut pos) as i32);
        }
        matches.push(indices);
    }
    let replaced = read_string(bytes, &mut pos);
    assert_eq!(pos, bytes.len());
    GoEval::Ok {
        is_match,
        first,
        num_subexp,
        subexp_names,
        matches,
        replaced,
    }
}

use std::fmt::Write;

pub const SEED: u64 = 0x86cc_8c0f_a230_b913;

pub struct Generator(u64);

impl Generator {
    pub fn new() -> Self {
        Self(SEED)
    }

    // SplitMix64 makes each run a reproducible prefix of a larger run.
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((u128::from(z ^ (z >> 31)) * n as u128) >> 64) as usize
    }

    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    pub fn pattern(&mut self) -> String {
        let mut out = String::new();
        self.expression(&mut out, 3);
        out
    }

    fn expression(&mut self, out: &mut String, depth: usize) {
        let branches = if self.below(3) == 0 { 2 } else { 1 };
        for i in 0..branches {
            if i != 0 {
                out.push('|');
            }
            for _ in 0..self.below(4) {
                self.piece(out, depth);
            }
        }
    }

    fn piece(&mut self, out: &mut String, depth: usize) {
        match self.below(8) {
            0 => out.push_str(self.pick(&["^", "$", r"\A", r"\z", r"\b", r"\B"])),
            1 => out.push_str(self.pick(&["(?i)", "(?m)", "(?s)", "(?U)", "(?im-s)", "(?-imsU)", r"\Q\E"])),
            _ => {
                if depth > 0 && self.below(3) == 0 {
                    out.push_str(self.pick(&["(", "(", "(?:", "(?P<x>", "(?<1>", "(?i:", "(?ms:", "(?U:", "(?-i:"]));
                    self.expression(out, depth - 1);
                    out.push(')');
                } else {
                    self.atom(out);
                }
                out.push_str(self.pick(&[
                    "", "", "", "", "?", "*", "+", "??", "*?", "+?", "{0}", "{0,0}", "{2}", "{1,}", "{0,2}", "{1,3}?",
                ]));
            }
        }
    }

    fn atom(&mut self, out: &mut String) {
        match self.below(8) {
            0 | 1 => out.push_str(self.pick(&["a", "b", "s", "k", "9", "_", "é", "界", "😀", "K", "ſ", "Σ"])),
            2 => out.push_str(self.pick(&[r"\t", r"\n", r"\+", r"\[", r"\\", r"\000", r"\141", r"\x7f"])),
            3 => out.push_str(self.pick(&[".", r"\d", r"\D", r"\w", r"\W", r"\s", r"\S"])),
            4 => out.push_str(self.pick(&[
                r"\pL",
                r"\p{Nd}",
                r"\P{Lu}",
                r"\p{Greek}",
                r"\p{Han}",
                r"[^\p{Latin}0-9]",
                r"[\P{Nd}\p{Cyrillic}]",
            ])),
            5 => {
                let lo = b'a' + self.below(26) as u8;
                let hi = lo + self.below(usize::from(b'z' - lo + 1)) as u8;
                out.push_str(self.pick(&["[", "[^"]));
                write!(out, "{}-{}", char::from(lo), char::from(hi)).unwrap();
                out.push_str(self.pick(&["", r"\w", ":", "[:digit:]", "[:^upper:]", "é-ö"]));
                out.push(']');
            }
            6 => out.push_str(self.pick(&[r"\Qa+b\E", r"\Q[a-z]{2}\E", r"\Q(?i)\E", r"\Qé.\E"])),
            _ => {
                let cp = self.below(0x11_0000 - 0x800);
                let cp = if cp < 0xd800 { cp } else { cp + 0x800 };
                write!(out, r"\x{{{cp:x}}}").unwrap();
            }
        }
    }
}

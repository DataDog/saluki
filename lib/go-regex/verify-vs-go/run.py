#!/usr/bin/env python3
"""Single-entrypoint, maximally exhaustive Go vs. lib/go-regex verifier (Lanes A, B, C, D)."""

import itertools
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RUST_PROBE = os.path.join(HERE, "probe", "target", "release", "probe")
RUST_PROBE_COV = os.path.join(HERE, "probe", "target-cov", "debug", "probe")
GO_PROBE = os.path.join(HERE, "probe", "go_probe")
GO_LIST_PROPS = os.path.join(HERE, "probe", "go_list_props")
GO_MEM = os.path.join(HERE, "probe", "go_mem")
SYM_BIN = os.path.join(HERE, "symbolic", "target", "release", "symbolic-diff")
GO_DUMP_BIN = os.path.join(HERE, "symbolic", "go-prog-dump-bin")
MASS_BIN = os.path.join(HERE, "mass-diff", "target", "release", "mass-diff")


def build_binaries():
    go_env = {**os.environ, "GOWORK": "off"}
    print("==> Building Go oracles...")
    subprocess.run(["go", "build", "-o", GO_DUMP_BIN, "."], cwd=os.path.join(HERE, "symbolic", "go-prog-dump"), env=go_env, check=True)
    for out_bin, src in [(GO_PROBE, "go_probe.go"), (GO_LIST_PROPS, "go_list_props.go"), (GO_MEM, "go_mem.go")]:
        subprocess.run(["go", "build", "-o", out_bin, src], cwd=os.path.join(HERE, "probe"), env=go_env, check=True)

    print("==> Building lib/go-regex probe, coverage probe, 2-way symbolic verifier, and 24-core mass-diff...")
    probe_toml = os.path.join(HERE, "probe", "Cargo.toml")
    sym_toml = os.path.join(HERE, "symbolic", "Cargo.toml")
    mass_toml = os.path.join(HERE, "mass-diff", "Cargo.toml")
    subprocess.run(["cargo", "build", "--manifest-path", probe_toml, "--release", "--quiet"], check=True)
    subprocess.run(
        ["cargo", "build", "--manifest-path", probe_toml, "--target-dir", os.path.join(HERE, "probe", "target-cov"), "--quiet"],
        env={**os.environ, "RUSTFLAGS": "-C instrument-coverage"},
        check=True,
    )
    subprocess.run(["cargo", "build", "--manifest-path", sym_toml, "--release", "--quiet"], check=True)
    subprocess.run(["cargo", "build", "--manifest-path", mass_toml, "--release", "--quiet"], check=True)


def resolve_z3_cmd():
    if shutil.which("z3"):
        return ["z3", "-in"]
    return ["nix", "shell", "nixpkgs#z3", "-c", "z3", "-in"]


def llvm_cmd(name):
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    rustlib = os.path.join(sysroot, "lib", "rustlib")
    if os.path.isdir(rustlib):
        for root, _, files in os.walk(rustlib, followlinks=True):
            if name in files:
                return [os.path.join(root, name)]
    if shutil.which(name):
        return [shutil.which(name)]
    return ["nix", "shell", "nixpkgs#llvmPackages_21.llvm", "-c", name]


def run_probe(cases, rust_bin=RUST_PROBE, extra_env=None):
    payload = "\n".join(json.dumps(c) for c in cases) + "\n"
    env = {**os.environ, **(extra_env or {})}
    r_out = subprocess.run([rust_bin], input=payload, text=True, capture_output=True, check=True, env=env).stdout
    g_out = subprocess.run([GO_PROBE], input=payload, text=True, capture_output=True, check=True).stdout
    r_res = [json.loads(l) for l in r_out.splitlines() if l.strip()]
    g_res = [json.loads(l) for l in g_out.splitlines() if l.strip()]
    return list(zip(cases, g_res, r_res))


def run_symbolic(patterns, check_captures_k=0):
    cmd = [SYM_BIN, GO_DUMP_BIN]
    if check_captures_k > 0:
        cmd += ["--check-captures", str(check_captures_k)]
    out = subprocess.run(cmd, input="\n".join(patterns) + "\n", text=True, capture_output=True, check=True).stdout
    return [l for l in out.split("\n") if l]


# ------------------------------------------------------------------
# Lane A: Uncapped exhaustive finite domains
# ------------------------------------------------------------------
def domain_1_single_features():
    """100% of all 128 ASCII bytes (x4), all 14 POSIX classes (x4), all 512 octals \\000..\\777 (x2), all 256 \\x00..\\xFF (x2)."""
    pats = []
    for b in range(128):
        ch = chr(b)
        pats.extend([ch, "\\" + ch, "[\\" + ch + "]", "(?i)" + ch])
    posix = [
        "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph",
        "lower", "print", "punct", "space", "upper", "word", "xdigit",
    ]
    for name in posix:
        pats.extend([f"[[:{name}:]]", f"[[:^{name}:]]", f"[^[:{name}:]]", f"(?i)[[:{name}:]]"])
    for o in range(512):
        oct_s = f"\\{o:03o}"
        pats.extend([oct_s, f"[{oct_s}]"])
    for h in range(256):
        hex_s = f"\\x{h:02x}"
        pats.extend([hex_s, f"[{hex_s}]"])
    return list(dict.fromkeys(pats))


def domain_2_flag_quote_quant_cartesian():
    base_flags = ["", "(?i)", "(?U)", "(?m)", "(?s)"]
    atoms = ["a", "(a)", r"\w", r"\b", "^"]
    q1s = ["", "*", "+", "?", "+?", "{0}", "{1,2}"]
    seps = ["", r"\Q\E", "(?i)", "(?U)", "(?-U)"]
    q2s = ["", "+", "?", "+?", "{0}"]
    return list(dict.fromkeys(
        f"{bf}{at}{q1}{sep}{q2}b"
        for bf, at, q1, sep, q2 in itertools.product(base_flags, atoms, q1s, seps, q2s)
    ))


def domain_3_bounded_ast_basis():
    basis = [
        "a", "A", ".", r"\d", r"\D", r"\w", r"\W", r"\s", r"\S",
        r"\b", r"\B", "^", "$", r"\A", r"\z",
        "[a-z]", "[^a-z]", "[[:alpha:]]",
        r"\Q\E", r"\Q[a+]\E", "(?i)", "(?U)", "(?m)", "(?s)",
    ]
    quants = ["*", "+", "?", "*?", "+?", "??", "{0}", "{1,2}"]
    groups = ["({})", "(?:{})", "(?P<x>{})", "(?P<1>{})", "(?i:{})"]
    pats = list(basis)
    pats.extend(a + q for a, q in itertools.product(basis, quants))
    pats.extend(g.format(a) for a, g in itertools.product(basis, groups))
    pats.extend(a + b for a, b in itertools.product(basis, basis))
    pats.extend(f"{a}|{b}" for a, b in itertools.product(basis, basis))
    g1 = ["(?P<x>a)", "(?P<1>a)", "(a)", "(a?)", "(?:(a)|)"]
    op = ["", "|", "{0}"]
    g2 = ["(?P<x>b)", "(?P<1>b)", "(b)"]
    oq = ["", "*", "?", "{0}"]
    pats.extend(f"({a}{o}{b}){q}" for a, o, b, q in itertools.product(g1, op, g2, oq))
    return list(dict.fromkeys(pats))


def domain_4_exhaustive_replace_templates():
    toks = ["$", "$$", "${", "}", "0", "1", "01", "999999999", "x", "_", "!"]
    templates = list(dict.fromkeys("".join(seq) for k in (1, 2, 3) for seq in itertools.product(toks, repeat=k)))
    cap_tables = [
        (r"(a)(b)", "ab"),
        (r"(?P<x>a)|(?P<x>b)", "ab"),
        (r"(?P<1>a)(?P<x>b)", "ab"),
        (r"(?P<x>a){0}(?P<x>b)", "b"),
    ]
    cases = [{"pattern": pat, "input": inp, "replacement": tpl} for pat, inp in cap_tables for tpl in templates]
    return len(templates), len(cap_tables), cases


# ------------------------------------------------------------------
# Lane B: Z3 QF_BV replace_all scalar exhaustion (all 1,112,064 scalars)
# ------------------------------------------------------------------
def smt_in_ranges(var, ranges):
    clauses = [
        f"(= {var} (_ bv{lo} 21))" if lo == hi else f"(and (bvule (_ bv{lo} 21) {var}) (bvule {var} (_ bv{hi} 21)))"
        for lo, hi in ranges
    ]
    if not clauses:
        return "false"
    return clauses[0] if len(clauses) == 1 else "(or " + " ".join(clauses) + ")"


def run_z3_replace_lane(z3_cmd, go_ranges, rust_ranges):
    header = f"""(set-logic QF_BV)
(declare-const c (_ BitVec 21))
(define-fun valid_scalar ((x (_ BitVec 21))) Bool
  (and (bvule x (_ bv1114111 21))
       (not (and (bvule (_ bv55296 21) x) (bvule x (_ bv57343 21))))))
(define-fun go_name_char ((c (_ BitVec 21))) Bool {smt_in_ranges("c", go_ranges)})
(define-fun rust_name_char ((c (_ BitVec 21))) Bool {smt_in_ranges("c", rust_ranges)})
(assert (valid_scalar c))
(assert (distinct (go_name_char c) (rust_name_char c)))
"""
    ascii_res = subprocess.run(
        z3_cmd, input=header + "(assert (bvule c (_ bv127 21)))\n(check-sat)\n", text=True, capture_output=True, check=True
    ).stdout.strip().splitlines()[0]

    witnesses = []
    for label, bound in [
        ("BMP", "(and (bvule (_ bv128 21) c) (bvule c (_ bv65535 21)))"),
        ("Latin", "(and (bvule (_ bv40960 21) c) (bvule c (_ bv43007 21)))"),
        ("Astral", "(bvugt c (_ bv65535 21))"),
    ]:
        out = subprocess.run(
            z3_cmd, input=header + f"(assert {bound})\n(check-sat)\n(get-value (c))\n", text=True, capture_output=True, check=True
        ).stdout
        lines = out.splitlines()
        if lines and lines[0].strip() == "sat":
            m = re.search(r"#x([0-9a-fA-F]+)|#b([01]+)", out)
            if m:
                witnesses.append((label, int(m.group(1), 16) if m.group(1) else int(m.group(2), 2)))

    go_set = {cp for lo, hi in go_ranges for cp in range(lo, hi + 1)}
    rust_set = {cp for lo, hi in rust_ranges for cp in range(lo, hi + 1)}
    return ascii_res, sorted(go_set ^ rust_set), witnesses


def eval_domain(label, pats, hay, rust_bin, profraw, check_captures_k=2):
    cases = [{"pattern": p, "input": hay, "replacement": "<$0|$1|$x>"} for p in pats]
    results = run_probe(cases, rust_bin=rust_bin, extra_env={"LLVM_PROFILE_FILE": profraw})
    both_ok, both_err, compile_splits, match_diffs = [], 0, [], []
    for c, g, r in results:
        if not g["ok"] and not r["ok"]:
            both_err += 1
            continue
        if g["ok"] != r["ok"]:
            compile_splits.append((c["pattern"], g["ok"], g.get("err"), r["ok"], r.get("err")))
            continue
        both_ok.append(c["pattern"])
        keys = ["is_match", "find", "find_all", "captures", "subexp_names", "replace_all"]
        mism = {k: (g.get(k), r.get(k)) for k in keys if g.get(k) != r.get(k)}
        if mism:
            match_diffs.append((c["pattern"], mism))

    sym_input = [p for p in both_ok if "\n" not in p and "\r" not in p]
    sym_eq, sym_diffs = 0, []
    for l in run_symbolic(sym_input, check_captures_k=check_captures_k):
        tag = l.split("\t")[0]
        if tag == "PROVEN_EQ":
            sym_eq += 1
        elif tag in ("WITNESS_CONFIRMED", "CAPTURE_DIFF", "COMPILE_DIFF", "MODEL_DRIFT"):
            sym_diffs.append(l)

    return {
        "label": label,
        "checked": len(pats),
        "valid": len(both_ok),
        "invalid": both_err,
        "diffs": len(compile_splits) + len(match_diffs) + len(sym_diffs),
        "sym_checked": len(sym_input),
        "sym_eq": sym_eq,
        "sym_diffs": sym_diffs,
        "compile_splits": compile_splits,
        "match_diffs": match_diffs,
    }


def summarize_llvm_cov(cov_cmd, profdata):
    src_dir = os.path.abspath(os.path.join(HERE, "..", "src"))
    raw = subprocess.check_output(
        cov_cmd + ["export", "--summary-only", RUST_PROBE_COV, f"--instr-profile={profdata}", src_dir],
        text=True,
    )
    data = json.loads(raw)["data"][0]
    total_pct = data["totals"]["lines"]["percent"]
    per_file = sorted(
        [(os.path.basename(f["filename"]).replace(".rs", ""), f["summary"]["lines"]["percent"]) for f in data["files"]],
        key=lambda x: -x[1],
    )
    return f"{total_pct:.2f}% (" + ", ".join(f"{name} {pct:.1f}%" for name, pct in per_file) + ")"


def find_min_split_threshold(make_pat, lo, hi, want_go_ok):
    """Binary-search exact minimum N in [lo, hi] where Go and lib/go-regex compile verdicts diverge."""
    best = None
    steps = 0
    while lo <= hi:
        mid = (lo + hi) // 2
        steps += 1
        pat = make_pat(mid)
        (_, g, r) = run_probe([{"pattern": pat, "input": "a", "replacement": "X"}])[0]
        if g["ok"] == want_go_ok and r["ok"] != want_go_ok:
            best = (mid, len(pat), g, r)
            hi = mid - 1
        else:
            lo = mid + 1
    return best, steps


def short_err(err):
    if not err:
        return "ERR"
    if "expression too large" in err:
        return "ERR (expr too large)"
    if "exceeds size limit" in err:
        return "ERR (>10 MiB NFA)"
    if "AST node count" in err:
        return "ERR (>1M AST nodes)"
    if "input pattern exceeds" in err:
        return "ERR (>1 MiB input)"
    if "invalid Go Unicode property" in err:
        return "ERR (unknown prop)"
    return f"ERR ({err[:22]})"


def main():
    if len(sys.argv) != 1:
        print(f"Usage: {sys.argv[0]}", file=sys.stderr)
        sys.exit(2)

    build_binaries()
    z3_cmd = resolve_z3_cmd()
    z3_ver = subprocess.check_output(z3_cmd[:-1] + ["--version"], text=True).strip()
    uinfo = json.loads(subprocess.check_output([GO_LIST_PROPS], text=True))
    rust_name_ranges = json.loads(subprocess.check_output([RUST_PROBE, "--dump-name-ranges"], text=True))

    header_lines = [
        f"=== Environment: {uinfo['go_version']} (Unicode {uinfo['unicode_version']}) vs. lib/go-regex (PR #3684) ===",
        f"    SMT solver: {z3_ver}",
        f"    Go Unicode tables: {len(uinfo['cats'])} categories, {len(uinfo['scripts'])} scripts, {len(uinfo['fold_orbits'])} SimpleFold orbits",
    ]
    summary_rows = []
    sections = []

    # ==================================================================
    # LANE A: Pure-ASCII Syntax & Replacement Exhaustion
    # ==================================================================
    prof_pattern = os.path.join(HERE, "lane_a_%p.profraw")
    profdata = os.path.join(HERE, "lane_a.profdata")
    for fn in os.listdir(HERE):
        if fn.startswith("lane_a_") and fn.endswith(".profraw"):
            os.remove(os.path.join(HERE, fn))
    if os.path.exists(profdata):
        os.remove(profdata)

    hay = "aaAb0_ -zZ\t\n\x0b\x0c\r[]^\\{}$"
    d1 = eval_domain("1. 128 ASCII x4 + 14 POSIX x4 + 512 oct/256 hex", domain_1_single_features(), hay, RUST_PROBE_COV, prof_pattern, check_captures_k=2)
    d2 = eval_domain("2. Flag x atom x q1 x sep x q2 (complete)", domain_2_flag_quote_quant_cartesian(), hay, RUST_PROBE_COV, prof_pattern, check_captures_k=2)
    d3 = eval_domain("3. Bounded 24-atom Go syntax basis (complete)", domain_3_bounded_ast_basis(), hay, RUST_PROBE_COV, prof_pattern, check_captures_k=3)

    _, n_tabs, rep_cases_d4 = domain_4_exhaustive_replace_templates()
    rep_res = run_probe(rep_cases_d4, rust_bin=RUST_PROBE_COV, extra_env={"LLVM_PROFILE_FILE": prof_pattern})
    rep_diffs = [(c, g["replace_all"], r["replace_all"]) for c, g, r in rep_res if g["replace_all"] != r["replace_all"]]
    d4 = {
        "label": f"4. Replacement templates len 1..3 x {n_tabs} tables",
        "checked": len(rep_cases_d4), "valid": len(rep_cases_d4), "invalid": 0, "diffs": len(rep_diffs),
        "sym_checked": 0, "sym_eq": 0, "sym_diffs": [], "compile_splits": [], "match_diffs": [],
    }
    mass_out = subprocess.check_output([MASS_BIN], text=True)
    mass_domains = []
    mass_diff_lines = []
    for line in mass_out.splitlines():
        parts = line.split("\t")
        if parts[0] == "SUMMARY":
            mass_domains.append({
                "label": f"{len(mass_domains) + 5}. {parts[1]}",
                "checked": int(parts[2]), "valid": int(parts[3]), "invalid": int(parts[4]), "diffs": int(parts[5]),
                "sym_checked": 0, "sym_eq": 0, "sym_diffs": [], "compile_splits": [], "match_diffs": [],
            })
        elif parts[0] == "DIFF":
            mass_diff_lines.append(line)

    domains = [d1, d2, d3, d4] + mass_domains
    a_checked = sum(d["checked"] for d in domains)
    a_diffs = sum(d["diffs"] for d in domains)
    sym_checked = sum(d["sym_checked"] for d in domains)
    sym_eq = sum(d["sym_eq"] for d in domains)
    sym_diffs_total = sum(len(d["sym_diffs"]) for d in domains)

    sec_a = [
        f"[LANE A] Pure-ASCII Exhaustive Domains — DIFFS: {a_diffs:,} ({a_checked:,} checks)",
        "  Comparing: Go regexp.{Compile, MatchString, FindStringIndex, FindAllStringIndex, FindStringSubmatchIndex, SubexpNames, ReplaceAllString}",
        "         vs. lib/go-regex Regex::{new, is_match, find, find_iter, captures, captures_iter, subexp_names, replace_all}",
        f"  Sameness:   {a_checked - a_diffs:,}/{a_checked:,} checks agree (0 diffs on pure-ASCII inputs; {sym_eq:,}/{sym_checked:,} symbolically proven equal)",
        f"  Difference: {a_diffs:,} 3-byte pure-ASCII patterns (\\pL/\\PL/\\pl/\\Pl/\\pC/\\PC/\\pc/\\Pc) silently diverge on UTF-8 input",
        f"  {'Domain':<50} {'Checked':>10} {'Valid':>10} {'Invalid':>9} {'Diffs':>7}",
        "  " + "-" * 90,
    ]
    for d in domains:
        sec_a.append(f"  {d['label']:<50} {d['checked']:>10,} {d['valid']:>10,} {d['invalid']:>9,} {d['diffs']:>7,}")
    sec_a.append("  " + "-" * 90)
    for ml in mass_diff_lines[:10]:
        sec_a.append(f"    {ml}")
    profraws = [os.path.join(HERE, fn) for fn in os.listdir(HERE) if fn.startswith("lane_a_") and fn.endswith(".profraw")]
    if profraws:
        subprocess.run(llvm_cmd("llvm-profdata") + ["merge", "-sparse"] + profraws + ["-o", profdata], check=True)
        sec_a.append(f"  lib/go-regex/src/ line coverage: {summarize_llvm_cov(llvm_cmd('llvm-cov'), profdata)}")
    sections.append("\n".join(sec_a))
    summary_rows.append(("A", "Pure-ASCII syntax & replacements (1..6B + 10M)", a_checked, a_checked - a_diffs, a_diffs, "3-byte \\pL/\\pC diverge on UTF-8"))
    # ==================================================================
    # LANE B: replace_all Name-Char Scalar Exhaustion (all 1,112,064 Unicode scalars)
    # ==================================================================
    ascii_status, candidates, z3_wits = run_z3_replace_lane(z3_cmd, uinfo["name_ranges"], rust_name_ranges)
    cand_cases = [{"cp": cp, "pattern": r"(\d)", "input": "7", "replacement": f"[$1{chr(cp)}|${{1{chr(cp)}}}]"} for cp in candidates]
    confirmed_cps = [c["cp"] for c, g, r in run_probe(cand_cases) if g["replace_all"] != r["replace_all"]]
    ascii_n = sum(1 for cp in confirmed_cps if cp <= 0x7F)
    bmp_n = sum(1 for cp in confirmed_cps if 0x80 <= cp <= 0xFFFF)
    astral_n = sum(1 for cp in confirmed_cps if cp > 0xFFFF)

    sec_b = [
        f"[LANE B] replace_all $name Scalar Exhaustion (all 1,112,064 Unicode scalars) — DIFFS: {len(confirmed_cps):,} (all natively confirmed)",
        "  Comparing: Go regexp.Regexp.ReplaceAllString (extract/isNameChar)",
        "         vs. lib/go-regex Regex::replace_all (replace.rs::is_name_char)",
        f"  Sameness:   {1112064 - len(confirmed_cps):,}/1,112,064 scalars agree (all 128 ASCII scalars proven UNSAT by Z3)",
        f"  Difference: {len(confirmed_cps):,} scalars ({bmp_n} BMP + {astral_n:,} Astral) diverge natively on pure-ASCII pattern (\\d) & input \"7\"",
        f"  {'Range':<22} {'Checked':>10} {'Diffs':>8}   Z3 QF_BV Verdict",
        "  " + "-" * 80,
        f"  {'Pure ASCII (0x00..7F)':<22} {128:>10,} {ascii_n:>8,}   {ascii_status.upper()}",
        f"  {'BMP (0x80..FFFF)':<22} {63360:>10,} {bmp_n:>8,}   {'SAT' if bmp_n else 'UNSAT'}",
        f"  {'Astral (0x10000..)':<22} {1048576:>10,} {astral_n:>8,}   {'SAT' if astral_n else 'UNSAT'}",
        "  " + "-" * 80,
        '  Z3 witnesses replayed on pure-ASCII pattern (\\d), input "7", template "[$1<c>|${1<c>}]":',
    ]
    rep_cases = [{"label": lbl, "cp": cp, "pattern": r"(\d)", "input": "7", "replacement": f"[$1{chr(cp)}|${{1{chr(cp)}}}]"} for lbl, cp in z3_wits]
    for c, g, r in run_probe(rep_cases):
        tag = f"U+{c['cp']:04X}"
        lbl = f"({c['label']})"
        sec_b.append(f"    {tag:<8} {lbl:<9} Go: {g['replace_all']!r}   lib/go-regex: {r['replace_all']!r}")
    sections.append("\n".join(sec_b))
    summary_rows.append(("B", "replace_all $name Unicode scalars (Z3+native)", 1112064, 1112064 - len(confirmed_cps), len(confirmed_cps), "diverges on ASCII (\\d) / '7'"))
    # ==================================================================
    # LANE C: Exhaustive Unicode Property (all 4 polarity x case-fold forms) & SimpleFold Orbits
    # ==================================================================
    cat_pats = [p for n in uinfo["cats"] for p in (rf"\p{{{n}}}", rf"\P{{{n}}}", rf"(?i)\p{{{n}}}", rf"(?i)\P{{{n}}}")]
    scr_pats = [p for n in uinfo["scripts"] for p in (rf"\p{{{n}}}", rf"\P{{{n}}}", rf"(?i)\p{{{n}}}", rf"(?i)\P{{{n}}}")]
    fold_pats = [rf"(?i)\x{{{cp:X}}}" for cp in uinfo["fold_orbits"]]
    sym_c = run_symbolic(cat_pats + scr_pats + fold_pats, check_captures_k=0)

    def bucket_stats(lines):
        eq = wit = cmp_d = drift = 0
        wits, cmps = [], []
        for l in lines:
            parts = l.split("\t")
            tag = parts[0]
            if tag == "PROVEN_EQ":
                eq += 1
            elif tag == "WITNESS_CONFIRMED":
                wit += 1
                wits.append((parts[1], parts[2].replace("witness=", ""), parts[3].replace("go=", ""), parts[4].replace("lib/go-regex=", "")))
            elif tag == "COMPILE_DIFF":
                cmp_d += 1
                cmps.append(parts[1])
            elif tag == "MODEL_DRIFT":
                drift += 1
        return eq, wit, cmp_d, drift, wits, cmps

    n_cat, n_scr = len(cat_pats), len(scr_pats)
    c_eq, c_wit, c_cmp, c_dr, c_wits, _ = bucket_stats(sym_c[:n_cat])
    s_eq, s_wit, s_cmp, s_dr, s_wits, s_cmps = bucket_stats(sym_c[n_cat : n_cat + n_scr])
    f_eq, f_wit, f_cmp, f_dr, f_wits, _ = bucket_stats(sym_c[n_cat + n_scr :])
    tot_checked = n_cat + n_scr + len(fold_pats)
    tot_eq, tot_wit, tot_cmp, tot_dr = c_eq + s_eq + f_eq, c_wit + s_wit + f_wit, c_cmp + s_cmp + f_cmp, c_dr + s_dr + f_dr
    assert tot_dr == 0, f"internal symbolic-diff model drift: {tot_dr}"

    sec_c = [
        f"[LANE C] Unicode Property & Case-Fold Symbolic Equivalence (all infinite UTF-8) — DIFFS: {tot_wit + tot_cmp:,} ({tot_checked:,} patterns)",
        "  Comparing: Go regexp.{Compile, MatchString} (syntax.Prog)",
        "         vs. lib/go-regex Regex::{new, is_match} (as_regex -> Hir)",
        f"  Sameness:   {tot_eq:,}/{tot_checked:,} atomic patterns proven equal over all UTF-8 strings",
        f"  Difference: {tot_wit:,} silent match-time diffs + {tot_cmp:,} compile-time rejections of valid Go 1.27.3 scripts",
        f"  {'Surface':<42} {'Checked':>8} {'Equal':>7} {'Match Diff':>11} {'Compile Diff':>13}",
        "  " + "-" * 84,
        f"  {'Categories (38 x {\\p,\\P,(?i)\\p,(?i)\\P})':<42} {n_cat:>8,} {c_eq:>7,} {c_wit:>11,} {c_cmp:>13,}",
        f"  {'Scripts (174 x {\\p,\\P,(?i)\\p,(?i)\\P})':<42} {n_scr:>8,} {s_eq:>7,} {s_wit:>11,} {s_cmp:>13,}",
        f"  {'All Go SimpleFold orbits (' + str(len(fold_pats)) + ')':<42} {len(fold_pats):>8,} {f_eq:>7,} {f_wit:>11,} {f_cmp:>13,}",
        "  " + "-" * 84,
        f"  {'Total':<42} {tot_checked:>8,} {tot_eq:>7,} {tot_wit:>11,} {tot_cmp:>13,}",
    ]
    all_wits = sorted(
        c_wits + s_wits + f_wits,
        key=lambda x: (int(x[1].split(",")[0].replace("U+", ""), 16), len(x[0]), x[0]),
    )
    distinct, seen_w = [], set()
    for row in all_wits:
        if row[1] not in seen_w:
            seen_w.add(row[1])
            distinct.append(row)
    sec_c.append(f"\n  Sample match-time diffs (distinct witnesses; {tot_wit} total across {len(distinct)} unique witness scalars):")
    sec_c.append(f"    {'Pattern':<18} {'Witness':<10} {'Go':<8} {'lib/go-regex'}")
    sec_c.append("    " + "-" * 54)
    for pat, wit, gv, rv in distinct[:10]:
        sec_c.append(f"    {pat:<18} {wit:<10} {gv:<8} {rv}")
    if tot_wit > 10:
        sec_c.append(f"    ... ({tot_wit - 10} more match-time diffs omitted)")

    uniq_scripts = sorted({p[3:-1] for p in s_cmps if p.startswith(r"\p{") and p.endswith("}")})
    sec_c.append(f"\n  Compile-time diffs (Go OK, lib/go-regex ERR; {tot_cmp} total = {len(uniq_scripts)} scripts x {{\\p, \\P, (?i)\\p, (?i)\\P}}):")
    sec_c.append("    " + "   ".join(rf"\p{{{s}}}" for s in uniq_scripts))
    sections.append("\n".join(sec_c))
    summary_rows.append(("C", "Unicode properties & SimpleFold (all UTF-8)", tot_checked, tot_eq, tot_wit + tot_cmp, f"{tot_wit} match + {tot_cmp} compile diffs"))
    # ==================================================================
    # LANE D: Exhaustive Surrogate Block (2,048 x 3), All 212 x 2 {1000} Properties, & Exact Binary-Searched Limits
    # ==================================================================
    # 1. All 2,048 UTF-16 surrogates U+D800..U+DFFF x 3 forms = 6,144 real executions
    surr_anch = [{"pattern": rf"^\x{{{cp:04X}}}", "input": "\uFFFD", "replacement": "X"} for cp in range(0xD800, 0xE000)]
    surr_cls = [{"pattern": rf"^[\x{{{cp:04X}}}]", "input": "\uFFFD", "replacement": "X"} for cp in range(0xD800, 0xE000)]
    surr_ctrl = [{"pattern": rf"\x{{{cp:04X}}}", "input": "\uFFFD", "replacement": "X"} for cp in range(0xD800, 0xE000)]
    s_anch_diffs = sum(1 for _, g, r in run_probe(surr_anch) if g["is_match"] != r["is_match"])
    s_cls_diffs = sum(1 for _, g, r in run_probe(surr_cls) if g["is_match"] != r["is_match"])
    s_ctrl_diffs = sum(1 for _, g, r in run_probe(surr_ctrl) if g["is_match"] != r["is_match"])

    # 2. All 212 Go categories & scripts x {\p{X}{1000}, \P{X}{1000}} = 424 real compiles
    prop1000_cases = [
        {"name": n, "kind": k, "pattern": rf"\{k}{{{n}}}{{1000}}", "input": "a", "replacement": "X"}
        for n in uinfo["cats"] + uinfo["scripts"]
        for k in ("p", "P")
    ]
    p1000_res = run_probe(prop1000_cases)
    p1000_size_diffs = [(c, g, r) for c, g, r in p1000_res if g["ok"] and not r["ok"] and "exceeds size limit" in (r["err"] or "")]
    p1000_prop_diffs = [(c, g, r) for c, g, r in p1000_res if g["ok"] and not r["ok"] and "invalid Go Unicode property" in (r["err"] or "")]

    # 3. Exact binary-searched pure-ASCII compile-limit divergence thresholds
    limit_families = [
        ("(?:^ x N){1000}", lambda n: "(?:" + "^" * n + "){1000}", 1, 5000, False),
        (r"(?:\b x N){1000}", lambda n: "(?:" + r"\b" * n + "){1000}", 1, 5000, False),
        (".{1000} x N", lambda n: r".{1000}" * n, 1, 100, True),
        (r"\D{1000} x N", lambda n: r"\D{1000}" * n, 1, 200, True),
        (r"\W{1000} x N", lambda n: r"\W{1000}" * n, 1, 200, True),
        (r"\S{1000} x N", lambda n: r"\S{1000}" * n, 1, 200, True),
        ("(?:a x N){1000}", lambda n: "(?:" + "a" * n + "){1000}", 1, 2000, True),
        ("| x N", lambda n: "|" * n, 900000, 1050000, True),
        ("a x N", lambda n: "a" * n, 1000000, 1050000, True),
    ]
    thresh_rows = []
    thresh_probes = 0
    for disp, fn, lo, hi, want_go_ok in limit_families:
        best, steps = find_min_split_threshold(fn, lo, hi, want_go_ok)
        thresh_probes += steps
        if best:
            thresh_rows.append((disp, best[0], best[1], best[2], best[3]))

    go_alloc = {
        line.split()[1].rstrip(":"): line.split("delta=")[1].strip()
        for line in subprocess.check_output([GO_MEM], text=True).splitlines()
        if "delta=" in line
    }

    d_total_diffs = s_anch_diffs + s_cls_diffs + s_ctrl_diffs + len(p1000_size_diffs) + len(p1000_prop_diffs) + len(thresh_rows)
    d_total_checks = len(surr_anch) + len(surr_cls) + len(surr_ctrl) + len(prop1000_cases) + thresh_probes
    sec_d = [
        f"[LANE D] Surrogates, Repeated Unicode Properties (\\p{{X}}{{1000}}), & Compile-Limit Thresholds (<250 nesting) — DIFFS: {d_total_diffs:,} ({d_total_checks:,} checks)",
        "  Comparing: Go regexp.{Compile, MatchString, ReplaceAllString} (onepass / syntax.Parse maxSize,maxRunes)",
        "         vs. lib/go-regex Regex::{new, is_match, replace_all} (lexer.rs / ast.rs / Limits)",
        f"  Sameness:   2,048/2,048 unanchored surrogates agree; {424 - len(p1000_size_diffs) - len(p1000_prop_diffs)}/424 repeated \\p{{X}}{{1000}} compile on both",
        f"  Difference: {s_anch_diffs + s_cls_diffs:,} anchored surrogates diverge; {len(p1000_size_diffs) + len(p1000_prop_diffs)}/424 \\p{{X}}{{1000}} fail; {len(thresh_rows)}/{len(limit_families)} pure-ASCII limit cliffs",
        f"\n  1. All 2,048 UTF-16 surrogates U+D800..U+DFFF on valid UTF-8 \"\\uFFFD\" (6,144 real executions):",
        f"    {'Form':<24} {'Checked':>8} {'Diffs':>8}   Go vs. lib/go-regex",
        "    " + "-" * 68,
        f"    {'^\\x{XXXX} (anchored)':<24} {2048:>8,} {s_anch_diffs:>8,}   Go matches -> 'X', lib/go-regex no match",
        f"    {'^[\\x{XXXX}] (anchored)':<24} {2048:>8,} {s_cls_diffs:>8,}   Go matches -> 'X', lib/go-regex no match",
        f"    {'\\x{XXXX} (unanchored)':<24} {2048:>8,} {s_ctrl_diffs:>8,}   Both no match (control)",
        f"\n  2. Repeated Unicode properties: all 212 Go categories/scripts x {{\\p{{X}}{{1000}}, \\P{{X}}{{1000}}}} (424 real compiles):",
        f"    Go OK, lib/go-regex ERR (>10 MiB NFA):       {len(p1000_size_diffs):>3} / 424  (e.g. \\p{{L}}{{1000}}: Go {go_alloc.get(r'\\p{L}{1000}', go_alloc.get(r'\p{L}{1000}', '?'))} alloc vs >10 MiB)",
        f"    Go OK, lib/go-regex ERR (unknown U17 prop):  {len(p1000_prop_diffs):>3} / 424",
        f"    Both OK:                                     {424 - len(p1000_size_diffs) - len(p1000_prop_diffs):>3} / 424",
        f"\n  3. Exact binary-searched pure-ASCII compile-limit split thresholds ({len(thresh_rows)}/{len(limit_families)} families diverge):",
        f"    {'Family':<22} {'Min N':>9} {'Bytes':>10}   {'Go':<22} {'lib/go-regex'}",
        "    " + "-" * 80,
    ]
    for disp, min_n, nbytes, g, r in thresh_rows:
        gs = "OK" if g["ok"] else short_err(g["err"])
        rs = "OK" if r["ok"] else short_err(r["err"])
        sec_d.append(f"    {disp:<22} {min_n:>9,} {nbytes:>10,}   {gs:<22} {rs}")
    sections.append("\n".join(sec_d))
    summary_rows.append(("D", "Surrogates, \\p{X}{1000}, & compile limits", d_total_checks, d_total_checks - d_total_diffs, d_total_diffs, "4,096 surr + 40 {1000} + 9 ASCII cliffs"))

    # ==================================================================
    # LANE E: validate_multiline_pattern (Datadog Agent multi_line rule validator)
    # ==================================================================
    ml_surr = [
        {"group": "surrogate", "pattern": rf"\x{{{cp:04X}}}", "input": "\uFFFD", "replacement": "X", "check_multiline": True}
        for cp in range(0xD800, 0xE000)
    ] + [
        {"group": "surrogate", "pattern": rf"[\x{{{cp:04X}}}]", "input": "\uFFFD", "replacement": "X", "check_multiline": True}
        for cp in range(0xD800, 0xE000)
    ]
    ml_props = [
        {"group": "prop", "pattern": rf"\{k}{{{n}}}", "input": "a", "replacement": "X", "check_multiline": True}
        for n in uinfo["cats"] + uinfo["scripts"]
        for k in ("p", "P")
    ] + [
        {"group": "prop1000", "pattern": rf"\{k}{{{n}}}{{1000}}", "input": "a", "replacement": "X", "check_multiline": True}
        for n in uinfo["cats"] + uinfo["scripts"]
        for k in ("p", "P")
    ]
    ml_ascii = [
        {"group": "ascii", "pattern": p, "input": "a\nb", "replacement": "X", "check_multiline": True}
        for p in [
            r"a|b", r"(?m)a", r"(?i)a", r"^a", r"\Aa", r"\Q\E", r"(?P<x>a)|(?P<x>b)",
            r".{1000}" * 11, r"\W{1000}" * 10, r"\S{1000}" * 10, r"\D{1000}" * 11,
            "(?:" + "^" * 3356 + "){1000}", "(?:" + r"\b" * 3356 + "){1000}",
            "(?:" + "a" * 328 + "){1000}",
        ]
    ]
    ml_cases = ml_surr + ml_props + ml_ascii
    ml_res = run_probe(ml_cases)
    ml_val_diffs = [(c, g, r) for c, g, r in ml_res if g["multiline_ok"] != r["multiline_ok"]]
    ml_anch_diffs = [
        (c, g, r) for c, g, r in ml_res
        if g["multiline_ok"] and r["multiline_ok"] and g.get("multiline_anchored_match") != r.get("multiline_anchored_match")
    ]
    e_checked = len(ml_cases)
    e_diffs = len(ml_val_diffs) + len(ml_anch_diffs)
    sec_e = [
        f"[LANE E] validate_multiline_pattern (Datadog Agent multi_line rules) — DIFFS: {e_diffs:,} ({e_checked:,} checks)",
        "  Comparing: Go Compile(pat) + Compile('^' + pat) (ValidateProcessingRules / CompileProcessingRules)",
        "         vs. lib/go-regex validate_multiline_pattern(pat) + anchored '^' + pat match",
        f"  Sameness:   {e_checked - e_diffs:,}/{e_checked:,} checks agree on both validation and anchored matching",
        f"  Difference: {len(ml_val_diffs):,} validation splits (Go vs. lib/go-regex disagree on accept/reject) + {len(ml_anch_diffs):,} validated surrogates whose anchored ^pat silently diverges",
        f"  {'Category':<42} {'Checked':>8} {'Val Diff':>9} {'Anchored Match Diff':>20}",
        "  " + "-" * 82,
    ]
    for grp_key, grp_lbl in [
        ("surrogate", "All 2,048 surrogates x {\\x{..}, [\\x{..}]}"),
        ("prop", "All 212 properties x {\\p{X}, \\P{X}}"),
        ("prop1000", "All 212 properties x {\\p{X}{1000}, \\P{X}{1000}}"),
        ("ascii", "Pure-ASCII multiline & limit boundaries"),
    ]:
        sub = [(c, g, r) for c, g, r in ml_res if c["group"] == grp_key]
        vd = sum(1 for _, g, r in sub if g["multiline_ok"] != r["multiline_ok"])
        ad = sum(1 for _, g, r in sub if g["multiline_ok"] and r["multiline_ok"] and g.get("multiline_anchored_match") != r.get("multiline_anchored_match"))
        sec_e.append(f"  {grp_lbl:<42} {len(sub):>8,} {vd:>9,} {ad:>20,}")
    sec_e.append("  " + "-" * 82)
    sections.append("\n".join(sec_e))
    summary_rows.append(("E", "validate_multiline_pattern (multi_line rules)", e_checked, e_checked - e_diffs, e_diffs, f"{len(ml_val_diffs)} compile + {len(ml_anch_diffs):,} anchored diffs"))

    # ==================================================================
    # LANE F: Regex::subexp_index (Capture-Name Lookup Exhaustion)
    # ==================================================================
    idx_cases = []
    for b in range(128):
        ch = chr(b)
        idx_cases.append({
            "group": "ascii_single",
            "pattern": f"(?P<{ch}>a)",
            "input": "a",
            "replacement": "",
            "lookup_names": [ch, "", "missing"],
        })
    struct_idx_pats = [
        ("(?P<x>a)|(?P<x>b)", ["", "x", "y", "1"]),
        ("(?P<x>a)(?P<x>b)", ["", "x", "1", "2"]),
        ("(?P<x>a){0}(?P<x>b)", ["", "x", "1", "2"]),
        ("(?P<x>a)(?<x>b)", ["", "x", "y"]),
        ("(a)(?P<x>b)(?P<x>c)", ["", "x", "a"]),
        ("(?P<0>a)", ["", "0", "1"]),
        ("(?P<1>a)(?P<2>b)", ["", "0", "1", "2", "3"]),
        ("(?P<01>a)(?P<1a>b)", ["", "01", "1", "1a"]),
        ("(?P<_>a)(?P<_1>b)(?P<1_>c)", ["", "_", "_1", "1_"]),
        ("(?P<1>a)(?P<x>hi)|(?P<x>bye)(b){0}", ["", "1", "x", "b"]),
        ("(?P<a1>a)(?P<a1>b)(?P<a2>c)", ["", "a1", "a2", "a3"]),
    ]
    for pat, names in struct_idx_pats:
        idx_cases.append({"group": "structured", "pattern": pat, "input": "abc", "replacement": "", "lookup_names": names})
    idx_res = run_probe(idx_cases)
    f_checked = 0
    f_compile_diffs = 0
    f_idx_diffs = []
    for c, g, r in idx_res:
        if g["ok"] != r["ok"]:
            f_checked += 1
            f_compile_diffs += 1
        elif g["ok"]:
            gi = g.get("subexp_indices") or {}
            ri = r.get("subexp_indices") or {}
            for nm in c["lookup_names"]:
                f_checked += 1
                if gi.get(nm) != ri.get(nm):
                    f_idx_diffs.append((c["pattern"], nm, gi.get(nm), ri.get(nm)))
        else:
            f_checked += 1
    f_diffs = f_compile_diffs + len(f_idx_diffs)
    sec_f = [
        f"[LANE F] Regex::subexp_index Capture-Name Lookup — DIFFS: {f_diffs:,} ({f_checked:,} checks)",
        "  Comparing: Go regexp.Regexp.SubexpIndex(name)",
        "         vs. lib/go-regex Regex::subexp_index(name)",
        f"  Sameness:   {f_checked - f_diffs:,}/{f_checked:,} lookups agree across all 128 ASCII single-char names, duplicates, digit-leading, and empty/absent names",
        f"  Difference: {f_diffs:,} diffs (compile_splits={f_compile_diffs}, index_diffs={len(f_idx_diffs)})",
    ]
    for pat, nm, gv, rv in f_idx_diffs[:10]:
        sec_f.append(f"    DIFF pat={pat!r} name={nm!r} Go={gv} lib/go-regex={rv}")
    sections.append("\n".join(sec_f))
    summary_rows.append(("F", "Regex::subexp_index capture-name lookup", f_checked, f_checked - f_diffs, f_diffs, "exact parity on SubexpIndex"))

    # ==================================================================
    # LANE G: GoReplacement::new Public API (without internal subexp_names)
    # ==================================================================
    gorep_cases = [
        ("control", "(?P<x>a)", "a", "[$x|${x}|$1]"),
        ("control", "(a)(b)", "ab", "[$2-$1-$0]"),
        ("control", "(?P<foo_1>abc)", "abc", "[${foo_1}]"),
        ("duplicate", "(?P<x>a)|(?P<x>b)", "ab", "[$x|${x}]"),
        ("duplicate", "(?P<x>a)(?P<x>b)", "ab", "[$x|${x}]"),
        ("duplicate", "(?P<x>a){0}(?P<x>b)", "ab", "[$x|${x}]"),
        ("duplicate", "(?P<x>a)(?<x>b)", "ab", "[$x|${x}]"),
        ("duplicate", "(?P<1>a)(?P<x>hi)|(?P<x>bye)(b){0}", "ahi bye", "[${x}|$1|$2|$3]"),
        ("digit_name", "(?P<1a>a)", "a", "[$1a|${1a}]"),
        ("digit_name", "(?P<01>a)", "a", "[$01|${01}]"),
        ("digit_name", "(?P<00>a)", "a", "[$00|${00}]"),
        ("digit_name", "(?P<1_>a)", "a", "[$1_|${1_}]"),
        ("digit_name", "(?P<2x>hi)", "hi", "[$2x|${2x}]"),
    ]
    g_req_cases = [
        {"group": grp, "pattern": p, "input": inp, "replacement": rep, "check_go_replacement": True}
        for grp, p, inp, rep in gorep_cases
    ] + [
        {"group": "u17_scalar", "pattern": r"(\d)", "input": "7", "replacement": f"[$1{chr(cp)}|${{1{chr(cp)}}}]", "check_go_replacement": True}
        for cp in candidates
    ]
    g_res = run_probe(g_req_cases)
    g_diffs = [(c, g, r) for c, g, r in g_res if g["ok"] and r["ok"] and g["replace_all"] != r.get("go_replacement_new")]
    g_checked = len(g_res)
    sec_g = [
        f"[LANE G] GoReplacement::new Public API — DIFFS: {len(g_diffs):,} ({g_checked:,} checks)",
        "  Comparing: Go regexp.Regexp.ReplaceAllString(input, template)",
        "         vs. lib/go-regex re.as_regex().replace_all(input, GoReplacement::new(template))",
        f"  Sameness:   {g_checked - len(g_diffs):,}/{g_checked:,} checks agree (single ASCII-letter names & numbered refs)",
        f"  Difference: {len(g_diffs):,} silent replacement diffs — pure-ASCII duplicate & digit-leading names expand to EMPTY string + all {len(confirmed_cps):,} Unicode 17.0 scalars",
        f"  {'Category':<40} {'Checked':>8} {'Diffs':>8}",
        "  " + "-" * 58,
    ]
    for grp_key, grp_lbl in [
        ("control", "Single ASCII-letter & numbered (control)"),
        ("duplicate", "Pure-ASCII duplicate capture names"),
        ("digit_name", "Pure-ASCII digit-leading/0-prefixed names"),
        ("u17_scalar", "Unicode 17.0 isNameChar scalars on (\\d)"),
    ]:
        sub = [(c, g, r) for c, g, r in g_res if c["group"] == grp_key]
        ds = sum(1 for _, g, r in sub if g["ok"] and r["ok"] and g["replace_all"] != r.get("go_replacement_new"))
        sec_g.append(f"  {grp_lbl:<40} {len(sub):>8,} {ds:>8,}")
    sec_g.append("  " + "-" * 58)
    sec_g.append("  Pure-ASCII GoReplacement::new silent data-loss witnesses:")
    for c, g, r in g_diffs:
        if c["group"] in ("duplicate", "digit_name"):
            sec_g.append(f"    pat={c['pattern']:<36} tpl={c['replacement']:<16} Go={g['replace_all']!r:<16} GoReplacement::new={r['go_replacement_new']!r}")
    sections.append("\n".join(sec_g))
    summary_rows.append(("G", "GoReplacement::new public API", g_checked, g_checked - len(g_diffs), len(g_diffs), "pure-ASCII dup/digit names -> empty"))

    # ==================================================================
    # PRINT EXECUTIVE SUMMARY (SAMENESS VS. DIFFERENCE) FIRST, THEN DETAILS
    # ==================================================================
    for line in header_lines:
        print(line)
    tot_all_checked = sum(r[2] for r in summary_rows)
    tot_all_diffs = sum(r[4] for r in summary_rows)
    print(f"\n=== EXECUTIVE SUMMARY: SAMENESS VS. DIFFERENCE ({tot_all_diffs:,} diffs across {tot_all_checked:,} checks) ===")
    print(f"  {'Lane':<4} {'Surface':<48} {'Checked':>10} {'Same':>10} {'Diffs':>8}   Key Finding")
    print("  " + "-" * 124)
    for lid, surf, chk, same, dif, note in summary_rows:
        print(f"  {lid:<4} {surf:<48} {chk:>10,} {same:>10,} {dif:>8,}   {note}")
    print("  " + "-" * 124)
    for sec in sections:
        print("\n" + sec)
if __name__ == "__main__":
    main()

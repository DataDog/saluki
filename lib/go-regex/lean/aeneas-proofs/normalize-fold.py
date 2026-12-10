"""Keep extracted Unicode tables and proof-only computations usable by Lean's kernel."""

import re
import sys
from pathlib import Path


TABLE = re.compile(
    r"((?:@\[[^\]]+\]\n)?def unicode_tables\.(SIMPLE_FOLD|LETTER_OR_DIGIT) : Slice \(Std\.U32 × Std\.U32\) :=\n"
    r"  Array\.to_slice\n    \(Array\.make (\d+)#usize )\[([\d#u32(),\s]+)\]\)"
)
PAIR = re.compile(r"\((\d+)#u32,\s+(\d+)#u32\)")


def chunk_table(match):
    table = match[2]
    prefix = {"SIMPLE_FOLD": "simpleFoldPart", "LETTER_OR_DIGIT": "letterOrDigitPart"}[table]
    table_rows = f"unicode_tables.{table.lower()}_rows"
    rows = PAIR.findall(match[4])
    if len(rows) != int(match[3]) or PAIR.sub("", match[4]).strip(", \t\n"):
        raise ValueError(f"unexpected extracted {table} table contents")
    if any(int(n) >= 2**32 for row in rows for n in row):
        raise ValueError(f"out-of-range extracted {table} rune")

    # Small declarations avoid one thousands-deep list term; the conversion
    # below is the same U32 bitvector literal for each checked natural number.
    parts = []
    for start in range(0, len(rows), 64):
        part = [f"({a}, {b})" for a, b in rows[start : start + 64]]
        body = ",\n".join("    " + ", ".join(part[i : i + 4]) for i in range(0, len(part), 4))
        parts.append(
            f"def {prefix}{len(parts)} : "
            f"{{rows : List (Nat × Nat) // rows.length = {len(part)}}} :=\n"
            f"  ⟨[\n{body}\n  ], rfl⟩"
        )
    names = [f"{prefix}{i}" for i in range(len(parts))]
    groups = [" ++ ".join(f"{n}.1" for n in names[i : i + 8]) for i in range(0, len(names), 8)]
    joined = " ++\n        ".join(groups)
    lengths = ",\n        ".join(
        ", ".join(f"{n}.2" for n in names[i : i + 8]) for i in range(0, len(names), 8)
    )
    prefix = (
        "\n\n".join(parts) + "\n\n"
        f"def {table_rows} : List (Nat × Nat) :=\n"
        f"  {joined}\n\n"
    )
    header = match[1].replace("@[global_simps, irreducible]\n", "@[irreducible]\n")
    header = header.replace(f"def unicode_tables.{table} :", f"noncomputable def unicode_tables.{table} :")
    return (
        f"{prefix}set_option maxRecDepth 4096 in\n{header}({table_rows}.map\n"
        "      (fun (a, b) => (⟨BitVec.ofNat 32 a⟩, ⟨BitVec.ofNat 32 b⟩)))\n"
        f"      (by simp only [{table_rows}, List.length_map, List.length_append,\n        {lengths}]; decide))"
    )
path = Path(sys.argv[1])
text, count = TABLE.subn(chunk_table, path.read_text())
if count != 2:
    raise ValueError("expected Aeneas SimpleFold and Letter-or-Digit tables")

# The proof model uses the extracted bodies, not executable Lean code. The
# pinned Lean compiler crashes in code generation for this partial fixpoint.
for name in (
    "unicode_tables.simple_fold_search", "unicode_tables.simple_fold", "compile.fold_literal_inst",
    "P.Insts.CoreOpsFunctionFnTupleU32U32.call", "P.Insts.CoreOpsFunctionFnMutTupleU32U32.call_mut",
    "P.Insts.CoreOpsFunctionFnOnceTupleU32U32.call_once", "P.Insts.CoreOpsFunctionFnOnceTupleU32U32",
    "P.Insts.CoreOpsFunctionFnMutTupleU32U32", "P.Insts.CoreOpsFunctionFnTupleU32U32", "prog.Inst.matches",
    "unicode_tables.letter_or_digit_search", "unicode_tables.is_unicode_letter_or_digit", "replace.is_name_rune",
):
    text, count = re.subn(
        rf"(?m)^def {re.escape(name)}(?=\s)",
        f"noncomputable def {name}",
        text,
    )
    if count != 1:
        raise ValueError(f"expected one Aeneas {name} definition")
path.write_text(text)

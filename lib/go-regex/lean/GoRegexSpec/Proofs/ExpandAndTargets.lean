import Lean
import GoRegexSpec.PikeVM
import GoRegexSpec.Expand

namespace GoRegexSpec.Proofs

-- Resolve names of the frozen implementation's private declarations during elaboration.
open Lean Elab Command in
local elab "open_frozen" mod:ident ns:ident : command => do
  let hidden := Name.num (`_private.GoRegexSpec ++ mod.getId) 0 ++ ns.getId
  modifyScope fun scope => { scope with openDecls := .simple hidden [] :: scope.openDecls }

section Expansion

open_frozen Expand GoRegexSpec

private theorem pieces_literal_prefix (pfx suffix : List Char) (fuel : Nat)
    (h : '$' ∉ pfx) :
    pieces (pfx.length + fuel) (pfx ++ suffix) = pfx.map .text ++ pieces fuel suffix := by
  induction pfx with
  | nil => simp
  | cons c pfx ih =>
    have hc : c ≠ '$' := fun he => h (he ▸ List.mem_cons_self)
    have hpfx : '$' ∉ pfx := fun hm => h (List.mem_cons_of_mem _ hm)
    simp only [List.length_cons, Nat.succ_add, List.cons_append, List.map_cons]
    rw [pieces.eq_3 _ _ _ (fun _ _ _ he _ => hc he) hc, ih hpfx]

private theorem append_text_prefix (pfx : List Char) (tokens : List ExpandPiece)
    (resolve : GroupRef → String) (out : String) :
    appendPieces (pfx.map .text ++ tokens) resolve out =
      appendPieces tokens resolve (out ++ String.ofList pfx) := by
  induction pfx generalizing out with
  | nil => simp
  | cons c pfx ih =>
    change appendPieces (pfx.map .text ++ tokens) resolve (out.push c) = _
    rw [ih, String.push_eq_append, String.ofList_cons, String.append_assoc]

private theorem appendPieces_left (tokens : List ExpandPiece) (resolve : GroupRef → String)
    (pre out : String) :
    appendPieces tokens resolve (pre ++ out) = pre ++ appendPieces tokens resolve out := by
  induction tokens generalizing out with
  | nil => rfl
  | cons token rest ih =>
    cases token <;> simp only [appendPieces, List.foldl_cons, String.push_eq_append] at ih ⊢ <;>
      rw [String.append_assoc, ih]

theorem expand_no_dollar_identity (template input : String) (names : Array String) (slots : Array Int)
    (h : '$' ∉ template.toList) : expand template input names slots = template := by
  have ht : expandPieces template = template.toList.map .text ++ [] := by
    simpa only [expandPieces, Nat.add_zero, List.append_nil, show pieces 0 [] = [] from rfl] using
      pieces_literal_prefix template.toList [] 0 h
  rw [expand, ht, append_text_prefix]
  change "" ++ String.ofList template.toList = template
  simp

theorem expand_double_dollar_sound (pfx tail input : String) (names : Array String) (slots : Array Int)
    (h : '$' ∉ pfx.toList) :
    expandPieces (pfx ++ "$$" ++ tail) = pfx.toList.map .text ++ (.text '$' :: expandPieces tail) ∧
    expand (pfx ++ "$$" ++ tail) input names slots = pfx ++ "$" ++ expand tail input names slots := by
  have hd : ("$$" ++ tail).toList = '$' :: '$' :: tail.toList := by
    rw [String.toList_append]
    rfl
  have ht : expandPieces (pfx ++ "$$" ++ tail) =
      pfx.toList.map .text ++ (.text '$' :: expandPieces tail) := by
    rw [String.append_assoc, expandPieces, String.toList_append, hd, List.length_append,
      pieces_literal_prefix _ _ _ h]
    rw [List.length_cons, List.length_cons, pieces.eq_1]
    rfl
  refine ⟨ht, ?_⟩
  simp only [expand, ht, append_text_prefix, String.empty_append, String.ofList_toList]
  let resolve := lookup input.toUTF8 names.toList slots
  change appendPieces (expandPieces tail) resolve (pfx ++ "$") =
    pfx ++ "$" ++ appendPieces (expandPieces tail) resolve ""
  simpa only [String.append_empty] using appendPieces_left (expandPieces tail) resolve (pfx ++ "$") ""

end Expansion

section Compiler

open_frozen PikeVM GoRegexSpec
open_frozen Syntax GoRegexSpec.Regexp

-- Lowering may copy or drop captures, but it cannot introduce an out-of-range index.
mutual
private def CaptureBound (n : Nat) : Core → Prop
  | Core.capture i body => i < n ∧ CaptureBound n body
  | Core.concat parts | Core.alternate parts => CaptureListBound n parts
  | Core.star body _ | Core.plus body _ | Core.quest body _ => CaptureBound n body
  | _ => True
termination_by structural r => r

private def CaptureListBound (n : Nat) : List Core → Prop
  | [] => True
  | r :: rs => CaptureBound n r ∧ CaptureListBound n rs
termination_by structural rs => rs
end

private theorem captureBound_append {n : Nat} {xs ys : List Core}
    (hx : CaptureListBound n xs) (hy : CaptureListBound n ys) :
    CaptureListBound n (xs ++ ys) := by
  induction xs with
  | nil => exact hy
  | cons x xs ih => exact ⟨hx.1, ih hx.2⟩

private theorem captureBound_replicate {n : Nat} {body : Core} (h : CaptureBound n body)
    (copies : Nat) : CaptureListBound n (List.replicate copies body) := by
  induction copies with
  | zero => trivial
  | succ copies ih => exact ⟨h, ih⟩

private theorem unary_bound {n : Nat} {body : Core} (h : CaptureBound n body)
    (op : Unary) (lazy : Bool) : CaptureBound n (unary op lazy body) := by
  cases op <;> cases body <;> simp only [unary, CaptureBound] at h ⊢ <;>
    first | exact h | trivial | (split <;> simpa only [CaptureBound] using h)

private theorem lowerRepeat_bound {n : Nat} {body : Core} (h : CaptureBound n body)
    (lo : Nat) (hi : Option Nat) (lazy : Bool) : CaptureBound n (lowerRepeat body lo hi lazy) := by
  have opts_bound (k : Nat) : CaptureBound n (k.repeat
      (fun rest => unary Unary.quest lazy (Core.concat [body, rest])) (unary Unary.quest lazy body)) := by
    induction k with
    | zero => exact unary_bound h Unary.quest lazy
    | succ k ih =>
      rw [Nat.repeat.eq_2]
      exact unary_bound (body := Core.concat [body, _]) ⟨h, ih, trivial⟩ Unary.quest lazy
  cases hi with
  | none =>
    cases lo with
    | zero => exact unary_bound h Unary.star lazy
    | succ k =>
      cases k with
      | zero => exact unary_bound h Unary.plus lazy
      | succ k =>
        exact captureBound_append (captureBound_replicate h (k + 1))
          ⟨unary_bound h Unary.plus lazy, trivial⟩
  | some hi =>
    simp only [lowerRepeat]
    split
    · trivial
    split
    · trivial
    split
    · exact h
    split
    · exact captureBound_replicate h lo
    split
    · exact opts_bound (hi - lo - 1)
    · exact captureBound_append (captureBound_replicate h lo) ⟨opts_bound _, trivial⟩

mutual
private theorem lower_bound (n : Nat) (r : Regexp)
    (h : ∀ cap ∈ r.captures, cap.1 < n) : CaptureBound n (lower r) := by
  cases r with
  | empty | noMatch | literal | charClass | emptyWidth => trivial
  | capture i name body =>
    rw [lower.eq_6]
    exact ⟨h (i, name) List.mem_cons_self,
      lower_bound n body (fun cap hc => h cap (List.mem_cons_of_mem _ hc))⟩
  | concat rs => exact lowerList_bound n rs h
  | alternate rs => exact lowerList_bound n rs h
  | star body lazy => exact unary_bound (lower_bound n body h) Unary.star lazy
  | plus body lazy => exact unary_bound (lower_bound n body h) Unary.plus lazy
  | quest body lazy => exact unary_bound (lower_bound n body h) Unary.quest lazy
  | rep body lo hi lazy =>
    by_cases hz : lo = 0 ∧ hi = some 0
    · obtain ⟨rfl, rfl⟩ := hz
      trivial
    · rw [lower.eq_13 _ _ _ _ (fun hl hh => hz ⟨hl, hh⟩)]
      exact lowerRepeat_bound (lower_bound n body h) lo hi lazy
termination_by structural r

private theorem lowerList_bound (n : Nat) (rs : List Regexp)
    (h : ∀ cap ∈ capturesList rs, cap.1 < n) : CaptureListBound n (lowerList rs) := by
  cases rs with
  | nil => trivial
  | cons r rs =>
    rw [lowerList.eq_2]
    refine ⟨lower_bound n r ?_, lowerList_bound n rs ?_⟩
    · exact fun cap hc => h cap (List.mem_append_left _ hc)
    · exact fun cap hc => h cap (List.mem_append_right _ hc)
termination_by structural rs
end

private theorem subexpNames_size (r : Regexp) : r.subexpNames.size = r.numSubexp + 1 := by
  have fold_size (caps : List (Nat × String)) (names : Array String) :
      (caps.foldl (fun ns (i, name) => if i == 0 then ns else ns.set! i name) names).size =
        names.size := by
    induction caps generalizing names with
    | nil => rfl
    | cons cap caps ih =>
      rcases cap with ⟨i, name⟩
      rw [List.foldl_cons, ih]
      dsimp only
      split <;> simp
  rw [Regexp.subexpNames, fold_size, Array.size_replicate, Regexp.numSubexp]

private theorem fold_max_bounds (caps : List (Nat × String)) (acc : Nat) :
    let n := caps.foldl (fun n c => max n c.1) acc
    acc ≤ n ∧ ∀ cap ∈ caps, cap.1 ≤ n := by
  induction caps generalizing acc with
  | nil => simp
  | cons cap caps ih =>
    simp only [List.foldl_cons]
    obtain ⟨hacc, hcaps⟩ := ih (max acc cap.1)
    refine ⟨Nat.le_trans (Nat.le_max_left _ _) hacc, ?_⟩
    intro c hc
    rcases List.mem_cons.mp hc with rfl | hc
    · exact Nat.le_trans (Nat.le_max_right _ _) hacc
    · exact hcaps c hc

private def ValidInst (n size : Nat) (i : Inst) : Prop :=
  (∀ target ∈ i.targets, target < size) ∧
    (match i with | .save slot _ => slot < 2 * n | _ => True)

private def ValidCode (n : Nat) (code : Array Inst) : Prop :=
  ∀ (pc : Nat) i, code[pc]? = some i → ValidInst n code.size i

-- Programs grow monotonically. The postcondition can use their new size.
private def Builds (n : Nat) (post : Nat → α → Prop) (m : CodeM α) (code : Array Inst) : Prop :=
  let (value, out) := m.run code
  code.size ≤ out.size ∧ ValidCode n out ∧ post out.size value

private abbrev EntryBuild (n : Nat) := Builds n (fun size pc : Nat => pc < size)

private theorem builds_pure {n : Nat} {post : Nat → α → Prop} {code : Array Inst} {a : α}
    (hc : ValidCode n code) (ha : post code.size a) : Builds n post (pure a) code :=
  ⟨Nat.le_refl _, hc, ha⟩

private theorem builds_bind {n : Nat} {pre : Nat → α → Prop} {post : Nat → β → Prop}
    {m : CodeM α} {k : α → CodeM β} {code : Array Inst}
    (hm : Builds n pre m code)
    (hk : ∀ a out, code.size ≤ out.size → ValidCode n out → pre out.size a → Builds n post (k a) out) :
    Builds n post (m >>= k) code := by
  rcases hrun : m.run code with ⟨a, out⟩
  have hr : (m >>= k).run code = (k a).run out := by
    rw [StateT.run_bind, hrun]
    rfl
  simp only [Builds, hrun] at hm
  have hnext := hk a out hm.1 hm.2.1 hm.2.2
  rcases hdone : (k a).run out with ⟨b, done⟩
  simp only [Builds, hdone] at hnext
  simp only [Builds, hr, hdone]
  exact ⟨Nat.le_trans hm.1 hnext.1, hnext.2⟩

private theorem builds_emit {n : Nat} {code : Array Inst} {inst : Inst}
    (hc : ValidCode n code) (hi : ValidInst n code.size inst) : EntryBuild n (emit inst) code := by
  change code.size ≤ (code.push inst).size ∧ ValidCode n (code.push inst) ∧
    code.size < (code.push inst).size
  have hsize : code.size ≤ (code.push inst).size := by simp
  refine ⟨hsize, ?_, by simp⟩
  intro pc i hget
  rw [Array.getElem?_push] at hget
  have hold : ValidInst n code.size i := by
    split at hget
    · cases hget
      exact hi
    · exact hc pc i hget
  exact ⟨fun target ht => Nat.lt_of_lt_of_le (hold.1 target ht) hsize, hold.2⟩

private theorem builds_patch {n pc : Nat} {code : Array Inst} {i : Inst}
    (hc : ValidCode n code) (hpc : pc < code.size) (hi : ValidInst n code.size i) :
    Builds n (fun size _ => size = code.size) (patch pc i) code := by
  change code.size ≤ (code.set! pc i).size ∧ ValidCode n (code.set! pc i) ∧
    (code.set! pc i).size = code.size
  rw [Array.set!_eq_setIfInBounds, Array.setIfInBounds, dite_eq_left hpc]
  refine ⟨by simp, ?_, Array.size_set hpc⟩
  intro j inst hget
  rw [Array.getElem?_set hpc] at hget
  rw [Array.size_set]
  split at hget
  · cases hget
    exact hi
  · exact hc j inst hget

private theorem split_valid {n size a b : Nat} (ha : a < size) (hb : b < size) :
    ValidInst n size (.split a b) := by
  refine ⟨?_, trivial⟩
  intro pc hp
  simp only [Inst.targets, List.mem_cons, List.not_mem_nil, or_false] at hp
  rcases hp with rfl | rfl <;> assumption

private theorem choice_valid {n size body next : Nat} (lazy : Bool)
    (hb : body < size) (hn : next < size) : ValidInst n size (choice lazy body next) := by
  cases lazy
  · exact split_valid hb hn
  · exact split_valid hn hb

private theorem literal_build {n next : Nat} {code : Array Inst} (rs : List UInt32)
    (foldCase : Bool) (hn : next < code.size) (hc : ValidCode n code) :
    EntryBuild n (rs.foldlM (fun pc r =>
      emit (.charClass (if foldCase then CharClass.foldRune r else CharClass.singleton r) pc)) next) code := by
  induction rs generalizing code next with
  | nil => exact builds_pure hc hn
  | cons r rs ih =>
    rw [List.foldlM_cons]
    refine builds_bind (builds_emit hc ?_) (fun pc out _ ho hp => ih (code := out) (next := pc) hp ho)
    simp [ValidInst, Inst.targets, hn]

-- Both loop forms reserve a valid placeholder, compile the body, then patch the split.
private theorem builds_loop {n next : Nat} {code : Array Inst} {body : Nat → CodeM Nat} (lazy : Bool)
    (hb : ∀ loop out, loop < out.size → ValidCode n out → EntryBuild n (body loop) out)
    (finish : Nat → Nat → CodeM Nat)
    (hf : ∀ loop entry out, loop < out.size → entry < out.size → next < out.size →
      ValidCode n out → EntryBuild n (finish loop entry) out)
    (hn : next < code.size) (hc : ValidCode n code) :
    EntryBuild n (do
      let loop ← emit .fail
      let entry ← body loop
      patch loop (choice lazy entry next)
      finish loop entry) code := by
  refine builds_bind (builds_emit hc (by simp [ValidInst, Inst.targets])) ?_
  intro loop out hsize ho hloop
  refine builds_bind (hb loop out hloop ho) ?_
  intro entry out' hsize' ho' hentry
  have hloop' := Nat.lt_of_lt_of_le hloop hsize'
  have hn' := Nat.lt_of_lt_of_le hn (Nat.le_trans hsize hsize')
  refine builds_bind (builds_patch ho' hloop' (choice_valid lazy hentry hn')) ?_
  intro _ done _ hd hsize''
  refine hf loop entry done ?_ ?_ ?_ hd <;> rw [hsize''] <;> assumption

mutual
private theorem compileCore_valid (n : Nat) (r : Core) (next : Nat) (code : Array Inst)
    (hr : CaptureBound n r) (hn : next < code.size) (hc : ValidCode n code) :
    EntryBuild n (compileCore next r) code := by
  cases r with
  | empty => exact builds_pure hc hn
  | fail => exact builds_pure hc (Nat.zero_lt_of_lt hn)
  | literal f rs => exact literal_build rs f hn hc
  | charClass rs => exact builds_emit hc (by simp [ValidInst, Inst.targets, hn])
  | emptyWidth kind => exact builds_emit hc (by simp [ValidInst, Inst.targets, hn])
  | capture i r =>
    rw [compileCore.eq_6]
    have hi : i < n := hr.1
    refine builds_bind (builds_emit hc ?_) ?_
    · simp [ValidInst, Inst.targets, hn]
      omega
    · intro close out _ ho hclose
      refine builds_bind (compileCore_valid n r close out hr.2 hclose ho) ?_
      intro start done _ hd hstart
      refine builds_emit hd ?_
      simp [ValidInst, Inst.targets, hstart]
      omega
  | concat rs => exact compileConcat_valid n rs next code hr hn hc
  | alternate rs => exact compileAlt_valid n rs next code hr hn hc
  | quest body lazy =>
    rw [compileCore.eq_9]
    refine builds_bind (compileCore_valid n body next code hr hn hc) ?_
    intro entry out hsize ho hentry
    exact builds_emit ho (choice_valid lazy hentry (Nat.lt_of_lt_of_le hn hsize))
  | star body lazy =>
    rw [compileCore.eq_10]
    refine builds_loop lazy (fun loop out hl ho => compileCore_valid n body loop out hr hl ho) _ ?_ hn hc
    intro loop entry out hl he hn' ho
    split
    · exact builds_emit ho (choice_valid lazy he hn')
    · exact builds_pure ho hl
  | plus body lazy =>
    rw [compileCore.eq_11]
    exact builds_loop lazy (fun loop out hl ho => compileCore_valid n body loop out hr hl ho)
      _ (fun _ _ _ _ he _ ho => builds_pure ho he) hn hc
termination_by structural r

private theorem compileConcat_valid (n : Nat) (rs : List Core) (next : Nat) (code : Array Inst)
    (hr : CaptureListBound n rs) (hn : next < code.size) (hc : ValidCode n code) :
    EntryBuild n (compileConcat next rs) code := by
  cases rs with
  | nil => exact builds_pure hc hn
  | cons r rs =>
    rw [compileConcat.eq_2]
    exact builds_bind (compileConcat_valid n rs next code hr.2 hn hc)
      (fun tail out _ ho ht => compileCore_valid n r tail out hr.1 ht ho)
termination_by structural rs

private theorem compileAlt_valid (n : Nat) (rs : List Core) (next : Nat) (code : Array Inst)
    (hr : CaptureListBound n rs) (hn : next < code.size) (hc : ValidCode n code) :
    EntryBuild n (compileAlt next rs) code := by
  cases rs with
  | nil => exact builds_pure hc (Nat.zero_lt_of_lt hn)
  | cons r rs =>
    cases rs with
    | nil => exact compileCore_valid n r next code hr.1 hn hc
    | cons b bs =>
      rw [compileAlt.eq_3 _ _ _ (List.cons_ne_nil _ _)]
      refine builds_bind (compileCore_valid n r next code hr.1 hn hc) ?_
      intro a out hsize ho ha
      refine builds_bind (compileAlt_valid n (b :: bs) next out hr.2 (Nat.lt_of_lt_of_le hn hsize) ho) ?_
      intro b' done hsize' hd hb
      exact builds_emit hd (split_valid (Nat.lt_of_lt_of_le ha hsize') hb)
termination_by structural rs
end

private theorem seed_valid_targets (n : Nat) : ValidCode n #[.fail, .accept] := by
  intro pc i h
  change ((#[].push Inst.fail).push Inst.accept)[pc]? = some i at h
  simp only [Array.getElem?_push, Array.getElem?_empty] at h
  split at h
  · cases h
    simp [ValidInst, Inst.targets]
  · split at h
    · cases h
      simp [ValidInst, Inst.targets]
    · contradiction

private theorem compiler_invariants_witness :
    let r := Regexp.star (.capture 1 "x" .empty) false
    let m := compileCore 1 (lower r)
    CaptureBound r.subexpNames.size (lower r) ∧
      EntryBuild r.subexpNames.size m #[.fail, .accept] ∧
      (m.run #[.fail, .accept]).2[2]? = some (.split 4 1) := by
  intro r
  have hcap : CaptureBound r.subexpNames.size (lower r) := by
    change 1 < 2 ∧ True
    decide
  exact ⟨hcap, compileCore_valid _ _ _ _ hcap (by decide) (seed_valid_targets _), rfl⟩

theorem compile_valid_targets (r : Regexp) :
    let p := compile r
    p.entry < p.size ∧
      (∀ (pc : Nat) (inst : Inst) (target : Nat),
        p.code[pc]? = some inst → target ∈ inst.targets → target < p.size) ∧
      (∀ (pc slot next : Nat), p.code[pc]? = some (Inst.save slot next) → slot < 2 * p.subexpNames.size) := by
  have hcaps : ∀ cap ∈ r.captures, cap.1 < r.subexpNames.size := by
    intro cap hm
    rw [subexpNames_size]
    exact Nat.lt_succ_of_le ((fold_max_bounds r.captures 0).2 cap hm)
  have hbuild := compileCore_valid r.subexpNames.size (lower r) 1 #[.fail, .accept]
    (lower_bound _ _ hcaps) (by decide) (seed_valid_targets _)
  rcases hrun : (compileCore 1 (lower r)).run #[.fail, .accept] with ⟨entry, code⟩
  simp only [Builds, hrun] at hbuild
  simp only [compile, hrun]
  exact ⟨hbuild.2.2, fun pc inst target hi ht => (hbuild.2.1 pc inst hi).1 target ht,
    fun pc slot next hi => (hbuild.2.1 pc (.save slot next) hi).2⟩

end Compiler

#print axioms expand_no_dollar_identity
#print axioms expand_double_dollar_sound
#print axioms compile_valid_targets

end GoRegexSpec.Proofs

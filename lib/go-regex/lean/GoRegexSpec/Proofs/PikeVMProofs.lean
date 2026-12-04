import GoRegexSpec.PikeVM
import Lean

namespace GoRegexSpec.Proofs

-- Open the kernel names of the frozen implementation, without changing its exports.
open Lean Elab Command in
local elab "open_pike_internals" : command => do
  let ns := Name.str (Name.num `_private.GoRegexSpec.PikeVM 0) "GoRegexSpec"
  modifyScope fun scope => { scope with openDecls := .simple ns [] :: scope.openDecls }

open_pike_internals

private abbrev Frames := Nat → List Nat

-- The permanent failure instruction may be reached from any capture scope.
private def Target (size : Nat) (frames : Frames) (scope : List Nat) (pc : Nat) : Prop :=
  pc < size ∧ (pc = 0 ∨ frames pc = scope)

private def InstFits (size : Nat) (frames : Frames) (scope : List Nat) : Inst → Prop
  | .fail => True
  | .accept => scope = []
  | .charClass _ pc | .emptyWidth _ pc => Target size frames scope pc
  | .split a b => Target size frames scope a ∧ Target size frames scope b
  | .save slot pc =>
      (∃ i, slot = 2 * i ∧ Target size frames (i :: scope) pc) ∨
      (∃ i parent, slot = 2 * i + 1 ∧ scope = i :: parent ∧ Target size frames parent pc)

private structure CodeFits (code : Array Inst) (frames : Frames) : Prop where
  failAtZero : code[0]? = some .fail
  inst : ∀ pc i, code[pc]? = some i → InstFits code.size frames (frames pc) i

private structure Extends (size : Nat) (frames : Frames) (size' : Nat) (frames' : Frames) : Prop where
  size_le : size ≤ size'
  eq_at : ∀ pc, pc < size → frames' pc = frames pc

private theorem Extends.refl (size : Nat) (frames : Frames) : Extends size frames size frames :=
  ⟨Nat.le_refl _, fun _ _ => rfl⟩

private theorem Extends.trans {n m k : Nat} {a b c : Frames}
    (ab : Extends n a m b) (bc : Extends m b k c) : Extends n a k c :=
  ⟨Nat.le_trans ab.size_le bc.size_le, fun pc h =>
    (bc.eq_at pc (Nat.lt_of_lt_of_le h ab.size_le)).trans (ab.eq_at pc h)⟩

private theorem Target.extend {size size' : Nat} {frames frames' : Frames} {scope : List Nat} {pc : Nat}
    (h : Target size frames scope pc) (he : Extends size frames size' frames') :
    Target size' frames' scope pc :=
  ⟨Nat.lt_of_lt_of_le h.1 he.size_le, h.2.imp_right fun hs => (he.eq_at pc h.1).trans hs⟩

private theorem InstFits.extend {size size' : Nat} {frames frames' : Frames} {scope : List Nat} {i : Inst}
    (h : InstFits size frames scope i) (he : Extends size frames size' frames') :
    InstFits size' frames' scope i := by
  cases i with
  | fail | accept => exact h
  | charClass | emptyWidth => exact Target.extend h he
  | split => exact ⟨Target.extend h.1 he, Target.extend h.2 he⟩
  | save =>
    rcases h with ⟨i, rfl, hi⟩ | ⟨i, parent, rfl, hs, hi⟩
    · exact Or.inl ⟨i, rfl, hi.extend he⟩
    · exact Or.inr ⟨i, parent, rfl, hs, hi.extend he⟩

private theorem choice_fits {size : Nat} {frames : Frames} {scope : List Nat} {a b : Nat}
    (lazy : Bool) (ha : Target size frames scope a) (hb : Target size frames scope b) :
    InstFits size frames scope (choice lazy a b) := by
  cases lazy
  · exact ⟨ha, hb⟩
  · exact ⟨hb, ha⟩

private def Compiled (before : Array Inst) (frames : Frames) (scope : List Nat)
    (out : Nat × Array Inst) : Prop :=
  ∃ frames', Extends before.size frames out.2.size frames' ∧
    CodeFits out.2 frames' ∧ Target out.2.size frames' scope out.1

private theorem Compiled.prepend {before middle : Array Inst} {frames midFrames : Frames}
    {scope : List Nat} {out : Nat × Array Inst}
    (he : Extends before.size frames middle.size midFrames) (h : Compiled middle midFrames scope out) :
    Compiled before frames scope out := by
  obtain ⟨outFrames, he', hv, ht⟩ := h
  exact ⟨outFrames, he.trans he', hv, ht⟩

private theorem emit_fits {code : Array Inst} {frames : Frames} {scope : List Nat} {i : Inst}
    (hc : CodeFits code frames) (hi : InstFits code.size frames scope i) :
    Compiled code frames scope (code.size, code.push i) := by
  let frames' := fun pc => if pc = code.size then scope else frames pc
  have he : Extends code.size frames (code.push i).size frames' := by
    refine ⟨by simp, ?_⟩
    intro pc hp
    simp [frames', Nat.ne_of_lt hp]
  have hzero : 0 < code.size := (Array.getElem?_eq_some_iff.mp hc.failAtZero).choose
  refine ⟨frames', he, ⟨?_, ?_⟩, by simp [Target, frames']⟩
  · rw [Array.getElem?_push, ite_eq_right (Nat.ne_of_lt hzero), hc.failAtZero]
  · intro pc inst hg
    rw [Array.getElem?_push] at hg
    by_cases hp : pc = code.size
    · subst pc
      simp at hg
      subst inst
      simpa [frames'] using hi.extend he
    · rw [ite_eq_right hp] at hg
      have hpc := (Array.getElem?_eq_some_iff.mp hg).choose
      rw [he.eq_at pc hpc]
      exact (hc.inst pc inst hg).extend he

private theorem patch_fits {code : Array Inst} {frames : Frames} {pc : Nat} {i : Inst}
    (hc : CodeFits code frames) (hn : pc ≠ 0) (hi : InstFits code.size frames (frames pc) i) :
    CodeFits (code.set! pc i) frames := by
  refine ⟨?_, ?_⟩
  · simp [hn, hc.failAtZero]
  · intro k inst hg
    simp only [Array.set!_eq_setIfInBounds, Array.getElem?_setIfInBounds] at hg
    by_cases h : pc = k
    · subst k
      by_cases hpc : pc < code.size
      · simp [hpc] at hg
        subst inst
        simpa using hi
      · simp [hpc] at hg
    · rw [ite_eq_right h] at hg
      simpa using hc.inst k inst hg

@[local simp] private theorem run_pure {α : Type} (a : α) (code : Array Inst) :
    (pure a : StateM (Array Inst) α).run code = (a, code) := rfl

@[local simp] private theorem run_bind {α β : Type} (m : StateM (Array Inst) α)
    (f : α → StateM (Array Inst) β) (code : Array Inst) :
    (m >>= f).run code = (f (m.run code).1).run (m.run code).2 := rfl

@[local simp] private theorem run_emit (i : Inst) (code : Array Inst) :
    (emit i).run code = (code.size, code.push i) := rfl

@[local simp] private theorem run_patch (pc : Nat) (i : Inst) (code : Array Inst) :
    (patch pc i).run code = ((), code.set! pc i) := rfl

private theorem literal_fits (runes : List UInt32) (foldCase : Bool) (next : Nat)
    (code : Array Inst) (frames : Frames) (scope : List Nat)
    (hc : CodeFits code frames) (hn : Target code.size frames scope next) :
    Compiled code frames scope
      ((runes.foldlM (fun pc r =>
        emit (.charClass (if foldCase then CharClass.foldRune r else CharClass.singleton r) pc)) next).run code) := by
  induction runes generalizing next code frames with
  | nil => exact ⟨frames, Extends.refl _ _, hc, hn⟩
  | cons r rest ih =>
    simp only [List.foldlM_cons, run_bind, run_emit]
    have he : Compiled code frames scope (code.size,
        code.push (.charClass (if foldCase then CharClass.foldRune r else CharClass.singleton r) next)) :=
      emit_fits hc hn
    obtain ⟨fs, he, hv, ht⟩ := he
    exact Compiled.prepend he (ih _ _ _ hv ht)

private theorem loop_fits {code : Array Inst} {frames : Frames} {scope : List Nat} {next : Nat}
    (hc : CodeFits code frames) (hn : Target code.size frames scope next) (lazy : Bool)
    (body : Core)
    (bodyFits : ∀ next code frames, CodeFits code frames → Target code.size frames scope next →
      Compiled code frames scope ((compileCore next body).run code)) :
    let out := (compileCore code.size body).run (code.push .fail)
    let patched := out.2.set! code.size (choice lazy out.1 next)
    ∃ frames', Extends code.size frames patched.size frames' ∧ CodeFits patched frames' ∧
      Target patched.size frames' scope out.1 ∧ Target patched.size frames' scope code.size := by
  dsimp only
  obtain ⟨f₁, e₁, c₁, t₁⟩ := emit_fits (scope := scope) hc (i := .fail) trivial
  obtain ⟨f₂, e₂, c₂, t₂⟩ := bodyFits _ _ _ c₁ t₁
  have e := e₁.trans e₂
  have hl := t₁.extend e₂
  have hz : code.size ≠ 0 := Nat.ne_of_gt (Array.getElem?_eq_some_iff.mp hc.failAtZero).choose
  have hs := hl.2.resolve_left hz
  have c := patch_fits c₂ hz (hs.symm ▸ choice_fits lazy t₂ (hn.extend e))
  exact ⟨f₂, by simpa using e, c, by simpa [Target] using t₂, by simpa [Target] using hl⟩

mutual
private theorem compileCore_fits (r : Core) (next : Nat) (code : Array Inst)
    (frames : Frames) (scope : List Nat) (hc : CodeFits code frames)
    (hn : Target code.size frames scope next) :
    Compiled code frames scope ((compileCore next r).run code) := by
  cases r with
  | empty =>
    rw [compileCore.eq_1]
    exact ⟨frames, Extends.refl _ _, hc, hn⟩
  | fail =>
    rw [compileCore.eq_2]
    exact ⟨frames, Extends.refl _ _, hc, (Array.getElem?_eq_some_iff.mp hc.failAtZero).choose, Or.inl rfl⟩
  | literal foldCase runes =>
    rw [compileCore.eq_3]
    exact literal_fits runes foldCase next code frames scope hc hn
  | charClass =>
    rw [compileCore.eq_4, run_emit]
    exact emit_fits hc hn
  | emptyWidth =>
    rw [compileCore.eq_5, run_emit]
    exact emit_fits hc hn
  | capture i body =>
    simp only [compileCore.eq_6, run_bind, run_emit]
    obtain ⟨f₁, e₁, c₁, t₁⟩ := emit_fits (scope := i :: scope) hc
      (i := .save (2*i + 1) next) (Or.inr ⟨i, scope, rfl, rfl, hn⟩)
    obtain ⟨f₂, e₂, c₂, t₂⟩ := compileCore_fits body _ _ _ _ c₁ t₁
    exact Compiled.prepend (e₁.trans e₂) (emit_fits c₂ (Or.inl ⟨i, rfl, t₂⟩))
  | concat parts =>
    rw [compileCore.eq_7]
    exact compileConcat_fits parts next code frames scope hc hn
  | alternate branches =>
    rw [compileCore.eq_8]
    exact compileAlt_fits branches next code frames scope hc hn
  | quest body lazy =>
    simp only [compileCore.eq_9, run_bind, run_emit]
    obtain ⟨f, e, c, t⟩ := compileCore_fits body next code frames scope hc hn
    exact Compiled.prepend e (emit_fits c (choice_fits lazy t (hn.extend e)))
  | star body lazy =>
    simp only [compileCore.eq_10, run_bind, run_emit, run_patch]
    obtain ⟨f, e, c, entry, loop⟩ :=
      loop_fits hc hn lazy body (fun _ _ _ c t => compileCore_fits body _ _ _ _ c t)
    split
    · rw [run_emit]
      exact Compiled.prepend e (emit_fits c (choice_fits lazy entry (hn.extend e)))
    · rw [run_pure]
      exact ⟨f, e, c, loop⟩
  | plus body lazy =>
    simp only [compileCore.eq_11, run_bind, run_emit, run_patch, run_pure]
    obtain ⟨f, e, c, entry, _⟩ :=
      loop_fits hc hn lazy body (fun _ _ _ c t => compileCore_fits body _ _ _ _ c t)
    exact ⟨f, e, c, entry⟩
termination_by structural r

private theorem compileConcat_fits (rs : List Core) (next : Nat) (code : Array Inst)
    (frames : Frames) (scope : List Nat) (hc : CodeFits code frames)
    (hn : Target code.size frames scope next) :
    Compiled code frames scope ((compileConcat next rs).run code) := by
  cases rs with
  | nil =>
    rw [compileConcat.eq_1]
    exact ⟨frames, Extends.refl _ _, hc, hn⟩
  | cons r rest =>
    simp only [compileConcat.eq_2, run_bind]
    obtain ⟨f, e, c, t⟩ := compileConcat_fits rest next code frames scope hc hn
    exact Compiled.prepend e (compileCore_fits r _ _ _ _ c t)
termination_by structural rs

private theorem compileAlt_fits (rs : List Core) (next : Nat) (code : Array Inst)
    (frames : Frames) (scope : List Nat) (hc : CodeFits code frames)
    (hn : Target code.size frames scope next) :
    Compiled code frames scope ((compileAlt next rs).run code) := by
  cases rs with
  | nil =>
    rw [compileAlt.eq_1]
    exact ⟨frames, Extends.refl _ _, hc, (Array.getElem?_eq_some_iff.mp hc.failAtZero).choose, Or.inl rfl⟩
  | cons r rest =>
    cases rest with
    | nil =>
      rw [compileAlt.eq_2]
      exact compileCore_fits r next code frames scope hc hn
    | cons a rest =>
      simp only [compileAlt.eq_3, run_bind, run_emit]
      obtain ⟨f₁, e₁, c₁, t₁⟩ := compileCore_fits r next code frames scope hc hn
      obtain ⟨f₂, e₂, c₂, t₂⟩ := compileAlt_fits (a :: rest) next _ _ _ c₁ (hn.extend e₁)
      exact Compiled.prepend (e₁.trans e₂) (emit_fits c₂ ⟨t₁.extend e₂, t₂⟩)
termination_by structural rs
end

private theorem compiled_code_fits (r : Regexp) :
    ∃ frames, CodeFits (compile r).code frames ∧ Target (compile r).size frames [] (compile r).entry := by
  let base : Array Inst := #[.fail, .accept]
  let frames : Frames := fun _ => []
  have hc : CodeFits base frames := by
    refine ⟨rfl, ?_⟩
    intro pc i h
    have hp := (Array.getElem?_eq_some_iff.mp h).choose
    have hpc : pc = 0 ∨ pc = 1 := by change pc < 2 at hp; omega
    rcases hpc with rfl | rfl <;> cases h <;> trivial
  obtain ⟨f, _, c, t⟩ := compileCore_fits (lower r) 1 base frames [] hc ⟨by decide, Or.inr rfl⟩
  exact ⟨f, c, t⟩

private def byteCount (chars : List Char) : Nat := (String.ofList chars).utf8ByteSize

private theorem byteCount_append (a b : List Char) : byteCount (a ++ b) = byteCount a + byteCount b := by
  simp only [byteCount, String.ofList_append, String.utf8ByteSize_append]

@[local simp] private theorem byteCount_singleton (c : Char) : byteCount [c] = c.utf8Size := by
  exact String.utf8ByteSize_singleton

private theorem length_le_byteCount (chars : List Char) : chars.length ≤ byteCount chars := by
  induction chars with
  | nil => exact Nat.zero_le _
  | cons c cs ih =>
    change cs.length + 1 ≤ byteCount ([c] ++ cs)
    rw [byteCount_append, byteCount_singleton]
    have := Char.utf8Size_pos c
    omega

private def offset (text : String) (pos : Nat) : Nat := byteCount (text.toList.take pos)

private theorem offset_mono (text : String) {a b : Nat} (h : a ≤ b) :
    offset text a ≤ offset text b := by
  have ht : (text.toList.take b).take a = text.toList.take a := by
    rw [List.take_take, Nat.min_eq_left h]
  unfold offset
  have he := byteCount_append ((text.toList.take b).take a) ((text.toList.take b).drop a)
  rw [List.take_append_drop, ht] at he
  omega

private theorem offset_end (text : String) : offset text text.length = text.utf8ByteSize := by
  unfold offset byteCount
  rw [← String.length_toList (s := text), List.take_length, String.ofList_toList]

private theorem length_le_bytes (text : String) : text.length ≤ text.utf8ByteSize := by
  simpa only [byteCount, String.ofList_toList, String.length_toList] using length_le_byteCount text.toList

private def decodeStep (st : Array Char × Array Nat × Nat) (c : Char) : Array Char × Array Nat × Nat :=
  (st.1.push c, st.2.1.push st.2.2, st.2.2 + c.utf8Size)

private theorem decodeFold (unread done : List Char) (offsets : Array Nat)
    (hsize : offsets.size = done.length)
    (hoff : ∀ k, k < done.length → offsets[k]? = some (byteCount (done.take k))) :
    let st := unread.foldl decodeStep (done.toArray, offsets, byteCount done)
    st.1 = (done ++ unread).toArray ∧ st.2.1.size = (done ++ unread).length ∧
    (∀ k, k < (done ++ unread).length → st.2.1[k]? = some (byteCount ((done ++ unread).take k))) ∧
    st.2.2 = byteCount (done ++ unread) := by
  induction unread generalizing done offsets with
  | nil =>
    simp only [List.foldl_nil, List.append_nil]
    exact ⟨trivial, hsize, hoff, trivial⟩
  | cons c cs ih =>
    have hsize' : (offsets.push (byteCount done)).size = (done ++ [c]).length := by simp [hsize]
    have hoff' : ∀ k, k < (done ++ [c]).length →
        (offsets.push (byteCount done))[k]? = some (byteCount ((done ++ [c]).take k)) := by
      intro k hk
      simp only [List.length_append, List.length_cons, List.length_nil, Nat.zero_add] at hk
      rw [Array.getElem?_push, hsize, List.take_append_of_le_length (by omega)]
      split
      · rename_i h
        rw [h, List.take_length]
      · exact hoff k (by omega)
    simp only [List.foldl_cons, decodeStep]
    simpa only [List.push_toArray, byteCount_append done [c], byteCount_singleton,
      List.append_assoc, List.singleton_append] using ih (done ++ [c]) _ hsize' hoff'

private theorem decode_correct (text : String) :
    Input.runes (decodeInput text) = text.toList.toArray ∧
    ∀ pos, pos ≤ text.length → (Input.offsets (decodeInput text))[pos]? = some (offset text pos) := by
  have h := decodeFold text.toList [] #[] rfl (by simp)
  simp only [List.nil_append] at h
  obtain ⟨hr, hs, hprefix, he⟩ := h
  refine ⟨hr, ?_⟩
  intro pos hp
  change ((text.toList.foldl decodeStep (#[], #[], 0)).2.1.push
    (text.toList.foldl decodeStep (#[], #[], 0)).2.2)[pos]? = some (offset text pos)
  change (text.toList.foldl decodeStep (#[], #[], 0)).2.1.size = text.toList.length at hs
  rw [Array.getElem?_push, hs]
  by_cases hp' : pos = text.toList.length
  · simp only [hp', ite_true, offset, List.take_length]
    exact congrArg some he
  · rw [ite_eq_right hp']
    apply hprefix
    rw [String.length_toList] at hp' ⊢
    omega

private theorem cursor_offset (text : String) {pos : Nat} (hp : pos ≤ text.length) :
    Cursor.byteIndex (Input.cursor (decodeInput text) pos) = offset text pos := by
  obtain ⟨h, hv⟩ := Array.getElem?_eq_some_iff.mp ((decode_correct text).2 pos hp)
  change (Input.offsets (decodeInput text))[pos]! = offset text pos
  exact (getElem!_pos (c := Input.offsets (decodeInput text)) (i := pos) h).trans hv

private theorem InstFits.target_lt {size : Nat} {frames : Frames} {scope : List Nat} {i : Inst}
    (hi : InstFits size frames scope i) (j : Nat) (hj : j ∈ i.targets) : j < size := by
  cases i with
  | fail | accept => simp [Inst.targets] at hj
  | charClass | emptyWidth =>
    simp only [Inst.targets, List.mem_singleton] at hj
    subst j
    exact hi.1
  | split =>
    simp [Inst.targets] at hj
    rcases hj with rfl | rfl
    · exact hi.1.1
    · exact hi.2.1
  | save =>
    simp only [Inst.targets, List.mem_singleton] at hj
    subst j
    rcases hi with ⟨_, _, h⟩ | ⟨_, _, _, _, h⟩ <;> exact h.1

private def ValidPcs (p : Program) (threads : List Thread) : Prop :=
  ∀ t ∈ threads, Thread.pc t < p.size

@[local simp] private theorem validPcs_cons (p : Program) (t : Thread) (ts : List Thread) :
    ValidPcs p (t :: ts) ↔ Thread.pc t < p.size ∧ ValidPcs p ts := by
  simp [ValidPcs]

private def fresh (seen : Array Bool) : Nat := seen.countP (! ·)

private theorem fresh_set (seen : Array Bool) (pc : Nat) (hp : pc < seen.size)
    (h : seen[pc]? ≠ some true) : fresh (seen.set! pc true) + 1 = fresh seen := by
  have hb : seen[pc] = false := by
    rw [Array.getElem?_eq_getElem hp] at h
    cases hb : seen[pc] <;> simp_all
  have hpos : 0 < fresh seen := by
    apply Array.countP_pos_iff.mpr
    refine ⟨false, Array.mem_iff_getElem.mpr ⟨pc, hp, hb⟩, rfl⟩
  unfold fresh at *
  rw [Array.set!_eq_setIfInBounds, Array.setIfInBounds_def, dite_eq_left hp, Array.countP_set hp, hb]
  simp only [Bool.not_false, Bool.not_true, ite_true, Bool.false_eq_true, ite_false, Nat.add_zero]
  omega

-- Pending pops cost one unit; each fresh instruction may enqueue two more.
-- A fresh instruction can also contribute at most one consuming thread.
private theorem advance_bounded (p : Program) (frames : Frames) (hc : CodeFits p.code frames)
    (here : Cursor) (fuel : Nat) (pending : List Thread) (seen : Array Bool) (revNext : List Thread)
    (steps : Nat) (hs : seen.size = p.size) (hf : pending.length + 2 * fresh seen ≤ fuel)
    (hp : ValidPcs p pending) (hn : revNext.length + fresh seen ≤ p.size) (hr : ValidPcs p revNext) :
    ∃ m next, PositionReport.result (advance p here fuel pending seen revNext steps) = .ok (m, next) ∧
      PositionReport.steps (advance p here fuel pending seen revNext steps) ≤ steps + fuel ∧
      next.length ≤ p.size ∧ ValidPcs p next := by
  induction fuel generalizing pending seen revNext steps with
  | zero =>
    cases pending with
    | nil =>
      rw [advance.eq_1]
      exact ⟨none, revNext.reverse, rfl, by simp, by rw [List.length_reverse]; omega,
        fun t h => hr t (List.mem_reverse.mp h)⟩
    | cons t ts =>
      simp only [List.length_cons] at hf
      omega
  | succ fuel ih =>
    cases pending with
    | nil =>
      rw [advance.eq_1]
      exact ⟨none, revNext.reverse, rfl, Nat.le_add_right _ _, by rw [List.length_reverse]; omega,
        fun t h => hr t (List.mem_reverse.mp h)⟩
    | cons t ts =>
      simp only [validPcs_cons] at hp
      obtain ⟨ht, hts⟩ := hp
      simp only [List.length_cons] at hf
      have cont (pending : List Thread) (seen : Array Bool) (revNext : List Thread)
          (hs' : seen.size = p.size) (hf' : pending.length + 2 * fresh seen ≤ fuel)
          (hp' : ValidPcs p pending) (hn' : revNext.length + fresh seen ≤ p.size) (hr' : ValidPcs p revNext) :
          let report := advance p here fuel pending seen revNext (steps + 1)
          ∃ m next, PositionReport.result report = .ok (m, next) ∧
            PositionReport.steps report ≤ steps + (fuel + 1) ∧ next.length ≤ p.size ∧ ValidPcs p next := by
        obtain ⟨m, next, hres, hstep, hl, hv⟩ :=
          ih pending seen revNext (steps + 1) hs' hf' hp' hn' hr'
        exact ⟨m, next, hres, show PositionReport.steps (advance p here fuel pending seen revNext (steps + 1)) ≤
          steps + (fuel + 1) from by omega, hl, hv⟩
      simp only [advance.eq_3, beq_iff_eq]
      by_cases visit : seen[Thread.pc t]? = some true
      · rw [ite_eq_left visit]
        exact cont ts seen revNext hs (by omega) hts hn hr
      · rw [ite_eq_right visit]
        let seen' := seen.set! (Thread.pc t) true
        have hs' : seen'.size = p.size := by simpa [seen'] using hs
        have hdrop : fresh seen' + 1 = fresh seen := fresh_set _ _ (hs ▸ ht) visit
        cases hi : p.code[Thread.pc t]? with
        | none =>
          have hnone := Array.getElem?_eq_none_iff.mp hi
          exact False.elim (Nat.not_lt_of_ge hnone ht)
        | some i =>
          have htgt := (hc.inst _ _ hi).target_lt
          cases i with
          | fail => exact cont ts seen' revNext hs' (by omega) hts (by omega) hr
          | accept =>
            exact ⟨some ⟨Thread.startByte t, Cursor.byteIndex here, Cursor.runeIndex here,
              ((Thread.slots t).set! 0 (Int.ofNat (Thread.startByte t))).set! 1 (Int.ofNat (Cursor.byteIndex here))⟩,
              revNext.reverse, rfl, by simp, by rw [List.length_reverse]; omega,
              fun t h => hr t (List.mem_reverse.mp h)⟩
          | split a b =>
            refine cont (Thread.mk a (Thread.startByte t) (Thread.slots t) ::
              Thread.mk b (Thread.startByte t) (Thread.slots t) :: ts) seen' revNext hs' ?_ ?_ (by omega) hr
            · simp only [List.length_cons]; omega
            · simp only [validPcs_cons]
              exact ⟨htgt a (by simp [Inst.targets]), htgt b (by simp [Inst.targets]), hts⟩
          | save slot pc =>
            refine cont (Thread.mk pc (Thread.startByte t) ((Thread.slots t).set! slot (Int.ofNat (Cursor.byteIndex here))) :: ts)
              seen' revNext hs' ?_ ?_ (by omega) hr
            · simp only [List.length_cons]; omega
            · exact (validPcs_cons _ _ _).mpr ⟨htgt pc (by simp [Inst.targets]), hts⟩
          | emptyWidth kind pc =>
            refine cont (if assertion kind here then Thread.mk pc (Thread.startByte t) (Thread.slots t) :: ts else ts)
              seen' revNext hs' ?_ ?_ (by omega) hr
            · split
              · simp only [List.length_cons]; omega
              · omega
            · split
              · exact (validPcs_cons _ _ _).mpr ⟨htgt pc (by simp [Inst.targets]), hts⟩
              · exact hts
          | charClass rs pc =>
            refine cont ts seen' (if (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) then
              Thread.mk pc (Thread.startByte t) (Thread.slots t) :: revNext else revNext) hs' (by omega) hts ?_ ?_
            · split
              · simp only [List.length_cons]; omega
              · omega
            · split
              · exact (validPcs_cons _ _ _).mpr ⟨htgt pc (by simp [Inst.targets]), hr⟩
              · exact hr

private theorem search_bounded (p : Program) (frames : Frames) (hc : CodeFits p.code frames)
    (he : p.entry < p.size) (input : Input) (blank : Array Int) (positions pos : Nat)
    (seeds : List Thread) (best : Option Match) (steps : Nat)
    (hl : seeds.length ≤ p.size) (hv : ValidPcs p seeds) :
    ∃ answer, (search p input blank positions pos seeds best steps).result = .ok answer ∧
      (search p input blank positions pos seeds best steps).steps ≤ steps + positionBudget p * positions := by
  induction positions generalizing pos seeds best steps with
  | zero => rw [search.eq_1]; exact ⟨best, rfl, by simp⟩
  | succ n ih =>
    rw [search.eq_2]
    split
    · exact ⟨best, rfl, Nat.le_add_right _ _⟩
    · let here := Input.cursor input pos
      let seeded := if best.isSome then seeds else seeds ++ [Thread.mk p.entry (Cursor.byteIndex here) blank]
      have hs : seeded.length ≤ p.size + 1 ∧ ValidPcs p seeded := by
        cases best
        · refine ⟨by simp [seeded]; omega, ?_⟩
          intro t ht
          simp only [seeded, Option.isSome_none, Bool.false_eq_true, ite_false, List.mem_append,
            List.mem_singleton] at ht
          rcases ht with h | rfl
          · exact hv t h
          · exact he
        · exact ⟨Nat.le_succ_of_le hl, hv⟩
      have hf : fresh (Array.replicate p.size false) = p.size := by
        simp [fresh, Array.countP_replicate]
      obtain ⟨m, next, hres, hstep, hlen, hpc⟩ :=
        advance_bounded p frames hc here (positionBudget p) seeded (Array.replicate p.size false) [] steps
          (by simp) (by rw [hf]; unfold positionBudget; omega) hs.2 (by simp [hf]) (by simp [ValidPcs])
      dsimp only
      rw [hres]
      dsimp only
      obtain ⟨answer, hanswer, hb⟩ := ih (pos + 1) next (m.or best)
        (PositionReport.steps (advance p here (positionBudget p) seeded (Array.replicate p.size false) [] steps)) hlen hpc
      refine ⟨answer, hanswer, ?_⟩
      calc
        _ ≤ _ := hb
        _ ≤ (steps + positionBudget p) + positionBudget p * n := Nat.add_le_add_right hstep _
        _ = _ := by rw [Nat.mul_succ]; omega

/-- The work bound counts actual popped threads. A run cannot meet it by exhausting fuel. -/
theorem pikevm_bounded_steps (r : Regexp) (input : String) (start : Nat) :
    let p := compile r
    let run := pikeSearch p input start
    (∃ answer, run.result = .ok answer) ∧ run.steps ≤ 4 * p.size * (input.utf8ByteSize + 1) := by
  dsimp only
  obtain ⟨frames, hc, he⟩ := compiled_code_fits r
  let p := compile r
  let decoded := decodeInput input
  let positions := (Input.runes decoded).size + 1 - start
  obtain ⟨answer, hresult, hstep⟩ := search_bounded p frames hc he.1 decoded
    (Array.replicate (2 * p.subexpNames.size) (-1)) positions start [] none 0 (by simp) (by simp [ValidPcs])
  refine ⟨⟨answer, hresult⟩, ?_⟩
  have hpos : positions ≤ input.utf8ByteSize + 1 := by
    have hl := length_le_bytes input
    simp only [positions, decoded, (decode_correct input).1, List.size_toArray, String.length_toList]
    omega
  have hbudget : positionBudget p ≤ 4 * p.size := by
    have hsize : 0 < p.size := (Array.getElem?_eq_some_iff.mp hc.failAtZero).choose
    unfold positionBudget
    omega
  have hb : (pikeSearch p input start).steps ≤ positionBudget p * positions := by
    change (search p decoded (Array.replicate (2*p.subexpNames.size) (-1)) positions start [] none 0).steps ≤ _
    simpa only [Nat.zero_add] using hstep
  exact Nat.le_trans hb (Nat.mul_le_mul hbudget hpos)

#print axioms pikevm_bounded_steps

private def Boundary (text : String) (byte : Nat) : Prop :=
  ∃ rune, rune ≤ text.length ∧ byte = offset text rune

private structure ByteRange (text : String) (lo hi byte : Nat) : Prop where
  lower : lo ≤ byte
  upper : byte ≤ hi
  boundary : Boundary text byte

private theorem ByteRange.widen {text : String} {lo hi hi' byte : Nat}
    (h : ByteRange text lo hi byte) (hhi : hi ≤ hi') : ByteRange text lo hi' byte :=
  ⟨h.lower, Nat.le_trans h.upper hhi, h.boundary⟩

private def CompletePair (text : String) (lo hi : Nat) (a b : Option Int) : Prop :=
  (a = some (-1) ∧ b = some (-1)) ∨
    ∃ l r : Nat, a = some (Int.ofNat l) ∧ b = some (Int.ofNat r) ∧
      ByteRange text lo hi l ∧ ByteRange text lo hi r ∧ l ≤ r

private theorem CompletePair.widen {text : String} {lo hi hi' : Nat} {a b : Option Int}
    (h : CompletePair text lo hi a b) (hhi : hi ≤ hi') : CompletePair text lo hi' a b := by
  rcases h with h | ⟨l, r, ha, hb, hl, hr, hle⟩
  · exact Or.inl h
  · exact Or.inr ⟨l, r, ha, hb, hl.widen hhi, hr.widen hhi, hle⟩

-- With a capture open, only the latest opening slot is constrained.
-- The closing slot may still hold a value from an earlier iteration.
private def SlotPair (text : String) (lo hi : Nat) (scope : List Nat) (i : Nat)
    (a b : Option Int) : Prop :=
  if i ∈ scope then ∃ l : Nat, a = some (Int.ofNat l) ∧ ByteRange text lo hi l
  else CompletePair text lo hi a b

private def SlotsFit (text : String) (lo hi n : Nat) (scope : List Nat) (slots : Array Int) : Prop :=
  slots.size = 2 * n ∧ ∀ i, i < n → SlotPair text lo hi scope i slots[2*i]? slots[2*i + 1]?

private theorem SlotsFit.widen {text : String} {lo hi hi' n : Nat} {scope : List Nat} {slots : Array Int}
    (h : SlotsFit text lo hi n scope slots) (hle : hi ≤ hi') : SlotsFit text lo hi' n scope slots := by
  refine ⟨h.1, ?_⟩
  intro i hi
  have ht := h.2 i hi
  unfold SlotPair at ht ⊢
  by_cases hm : i ∈ scope
  · rw [ite_eq_left hm] at ht ⊢
    obtain ⟨l, ha, hl⟩ := ht
    exact ⟨l, ha, hl.widen hle⟩
  · rw [ite_eq_right hm] at ht ⊢
    exact ht.widen hle

private theorem slot_set_self {xs : Array Int} {i : Nat} {v : Int} (h : i < xs.size) :
    (xs.set! i v)[i]? = some v := by
  simp [h]

private theorem slot_set_other {xs : Array Int} {i j : Nat} {v : Int} (h : i ≠ j) :
    (xs.set! i v)[j]? = xs[j]? := by
  rw [Array.set!_eq_setIfInBounds, Array.getElem?_setIfInBounds, ite_eq_right h]

private theorem slots_blank (text : String) (byte n : Nat) :
    SlotsFit text byte byte n [] (Array.replicate (2 * n) (-1)) := by
  refine ⟨by simp, ?_⟩
  intro i hi
  exact Or.inl ⟨by simp [show 2*i < 2*n by omega], by simp [show 2*i+1 < 2*n by omega]⟩

private theorem slots_open {text : String} {lo hi n i : Nat} {scope : List Nat} {slots : Array Int}
    (h : SlotsFit text lo hi n scope slots) (hcur : ByteRange text lo hi hi) :
    SlotsFit text lo hi n (i :: scope) (slots.set! (2*i) (Int.ofNat hi)) := by
  refine ⟨by simpa using h.1, ?_⟩
  intro j hj
  by_cases he : j = i
  · subst j
    unfold SlotPair
    rw [ite_eq_left (List.mem_cons_self ..), slot_set_self (by have := h.1; omega)]
    exact ⟨hi, rfl, hcur⟩
  · have hmem : j ∈ i :: scope ↔ j ∈ scope := by simp [he]
    rw [slot_set_other (by omega), slot_set_other (by omega)]
    simpa only [SlotPair, hmem] using h.2 j hj

private theorem slots_close {text : String} {lo hi n i : Nat} {scope : List Nat} {slots : Array Int}
    (h : SlotsFit text lo hi n (i :: scope) slots) (hcur : ByteRange text lo hi hi) :
    SlotsFit text lo hi n scope (slots.set! (2*i + 1) (Int.ofNat hi)) := by
  refine ⟨by simpa using h.1, ?_⟩
  intro j hj
  by_cases he : j = i
  · subst j
    have hopen := h.2 i hj
    unfold SlotPair at hopen ⊢
    rw [ite_eq_left (List.mem_cons_self ..)] at hopen
    obtain ⟨l, hl, hr⟩ := hopen
    rw [slot_set_other (by omega), slot_set_self (by have := h.1; omega)]
    by_cases hm : i ∈ scope
    · exact (ite_eq_left hm).symm ▸ ⟨l, hl, hr⟩
    · exact (ite_eq_right hm).symm ▸ Or.inr ⟨l, hi, hl, rfl, hr, hcur, hr.upper⟩
  · have hmem : j ∈ i :: scope ↔ j ∈ scope := by simp [he]
    rw [SlotPair, slot_set_other (by omega), slot_set_other (by omega)]
    simpa only [SlotPair, hmem] using h.2 j hj

private structure ThreadData (text : String) (lo hi n : Nat) (scope : List Nat)
    (start : Nat) (slots : Array Int) : Prop where
  startRange : ByteRange text lo hi start
  captures : SlotsFit text start hi n scope slots

private def ThreadFits (text : String) (lo hi n : Nat) (frames : Frames) (t : Thread) : Prop :=
  Thread.pc t = 0 ∨ ThreadData text lo hi n (frames (Thread.pc t)) (Thread.startByte t) (Thread.slots t)

private theorem ThreadFits.widen {text : String} {lo hi hi' n : Nat} {frames : Frames} {t : Thread}
    (h : ThreadFits text lo hi n frames t) (hle : hi ≤ hi') : ThreadFits text lo hi' n frames t :=
  h.imp_right fun ht => ⟨ht.startRange.widen hle, ht.captures.widen hle⟩

private theorem thread_at_target {text : String} {lo hi n size pc start : Nat} {frames : Frames}
    {scope : List Nat} {slots : Array Int} (h : Target size frames scope pc)
    (ht : ThreadData text lo hi n scope start slots) : ThreadFits text lo hi n frames (Thread.mk pc start slots) := by
  rcases h.2 with h | h
  · exact Or.inl h
  · exact Or.inr (h.symm ▸ ht)

private def AllThreads (good : Thread → Prop) (threads : List Thread) : Prop := ∀ t ∈ threads, good t

@[local simp] private theorem allThreads_cons (good : Thread → Prop) (t : Thread) (ts : List Thread) :
    AllThreads good (t :: ts) ↔ good t ∧ AllThreads good ts := by
  simp [AllThreads]

private structure MatchFits (text : String) (lo n : Nat) (m : Match) : Prop where
  startRange : ByteRange text lo m.endByte m.startByte
  endRune : m.endRune ≤ text.length
  endByte : m.endByte = offset text m.endRune
  slotCount : m.slots.size = 2*n
  rootStart : m.slots[0]? = some (Int.ofNat m.startByte)
  rootEnd : m.slots[1]? = some (Int.ofNat m.endByte)
  groups : ∀ i, i < n → CompletePair text m.startByte m.endByte m.slots[2*i]? m.slots[2*i + 1]?

private def acceptedMatch (t : Thread) (here : Cursor) : Match :=
  ⟨Thread.startByte t, Cursor.byteIndex here, Cursor.runeIndex here,
    ((Thread.slots t).set! 0 (Int.ofNat (Thread.startByte t))).set! 1 (Int.ofNat (Cursor.byteIndex here))⟩

private theorem accept_fits {text : String} {lo n : Nat} {t : Thread} {here : Cursor}
    (hn : 0 < n) (hpos : Cursor.runeIndex here ≤ text.length)
    (hbyte : Cursor.byteIndex here = offset text (Cursor.runeIndex here))
    (ht : ThreadData text lo (Cursor.byteIndex here) n [] (Thread.startByte t) (Thread.slots t)) :
    MatchFits text lo n (acceptedMatch t here) := by
  have hsize := ht.captures.1
  have ha : (acceptedMatch t here).slots[0]? = some (Int.ofNat (Thread.startByte t)) := by
    unfold acceptedMatch
    rw [slot_set_other (by decide), slot_set_self (by omega)]
  have hb : (acceptedMatch t here).slots[1]? = some (Int.ofNat (Cursor.byteIndex here)) := by
    unfold acceptedMatch
    apply slot_set_self
    simp only [Array.set!_eq_setIfInBounds, Array.size_setIfInBounds]
    omega
  refine ⟨ht.startRange, hpos, hbyte, by simpa [acceptedMatch] using hsize, ha, hb, ?_⟩
  intro i hi
  by_cases hz : i = 0
  · subst i
    exact Or.inr ⟨_, _, ha, hb, ⟨Nat.le_refl _, ht.startRange.upper, ht.startRange.boundary⟩,
      ⟨ht.startRange.upper, Nat.le_refl _, ⟨_, hpos, hbyte⟩⟩, ht.startRange.upper⟩
  · have h₀ : (acceptedMatch t here).slots[2*i]? = (Thread.slots t)[2*i]? := by
      unfold acceptedMatch
      rw [slot_set_other (by omega), slot_set_other (by omega)]
    have h₁ : (acceptedMatch t here).slots[2*i + 1]? = (Thread.slots t)[2*i + 1]? := by
      unfold acceptedMatch
      rw [slot_set_other (by omega), slot_set_other (by omega)]
    rw [h₀, h₁]
    exact ht.captures.2 i hi

private theorem advance_captures (p : Program) (frames : Frames) (hc : CodeFits p.code frames)
    (text : String) (lo n : Nat) (hn : 0 < n) (here : Cursor)
    (hpos : Cursor.runeIndex here ≤ text.length)
    (hbyte : Cursor.byteIndex here = offset text (Cursor.runeIndex here))
    (fuel : Nat) (pending : List Thread) (seen : Array Bool) (revNext : List Thread) (steps : Nat)
    (m : Option Match) (next : List Thread)
    (hp : AllThreads (ThreadFits text lo (Cursor.byteIndex here) n frames) pending)
    (hr : AllThreads (ThreadFits text lo (Cursor.byteIndex here) n frames) revNext)
    (hresult : PositionReport.result (advance p here fuel pending seen revNext steps) = .ok (m, next)) :
    AllThreads (ThreadFits text lo (Cursor.byteIndex here) n frames) next ∧
      (∀ a, m = some a → MatchFits text lo n a) := by
  induction fuel generalizing pending seen revNext steps with
  | zero =>
    cases pending with
    | nil =>
      rw [advance.eq_1] at hresult
      cases hresult
      exact ⟨fun t ht => hr t (List.mem_reverse.mp ht), by simp⟩
    | cons t ts => cases hresult
  | succ fuel ih =>
    cases pending with
    | nil =>
      rw [advance.eq_1] at hresult
      cases hresult
      exact ⟨fun t ht => hr t (List.mem_reverse.mp ht), by simp⟩
    | cons t ts =>
      obtain ⟨ht, hts⟩ := (allThreads_cons _ _ _).mp hp
      simp only [advance.eq_3, beq_iff_eq] at hresult
      by_cases visit : seen[Thread.pc t]? = some true
      · rw [ite_eq_left visit] at hresult
        exact ih _ _ _ _ hts hr hresult
      · rw [ite_eq_right visit] at hresult
        cases hi : p.code[Thread.pc t]? with
        | none => simp [hi] at hresult
        | some i =>
          simp only [hi] at hresult
          have hins := hc.inst _ _ hi
          have dataOf (hne : i ≠ .fail) :
              ThreadData text lo (Cursor.byteIndex here) n (frames (Thread.pc t)) (Thread.startByte t) (Thread.slots t) := by
            apply ht.resolve_left
            intro hzero
            rw [hzero, hc.failAtZero] at hi
            exact hne (Option.some.inj hi).symm
          cases i with
          | fail => exact ih _ _ _ _ hts hr hresult
          | accept =>
            change Except.ok (some (acceptedMatch t here), revNext.reverse) = .ok (m, next) at hresult
            cases hresult
            refine ⟨fun t ht => hr t (List.mem_reverse.mp ht), ?_⟩
            intro a ha
            cases ha
            exact accept_fits hn hpos hbyte (hins ▸ dataOf (by intro h; cases h))
          | split a b =>
            have dt := dataOf (by intro h; cases h)
            refine ih _ _ _ _ ?_ hr hresult
            simp only [allThreads_cons]
            exact ⟨thread_at_target hins.1 dt, thread_at_target hins.2 dt, hts⟩
          | save slot pc =>
            have dt := dataOf (by intro h; cases h)
            have hcur : ByteRange text (Thread.startByte t) (Cursor.byteIndex here) (Cursor.byteIndex here) :=
              ⟨dt.startRange.upper, Nat.le_refl _, ⟨_, hpos, hbyte⟩⟩
            refine ih _ _ _ _ ((allThreads_cons _ _ _).mpr ⟨?_, hts⟩) hr hresult
            rcases hins with ⟨i, rfl, hpc⟩ | ⟨i, scope, rfl, hscope, hpc⟩
            · exact thread_at_target hpc ⟨dt.startRange, slots_open dt.captures hcur⟩
            · exact thread_at_target hpc ⟨dt.startRange, slots_close (hscope ▸ dt.captures) hcur⟩
          | emptyWidth kind pc =>
            have dt := dataOf (by intro h; cases h)
            refine ih (if assertion kind here then Thread.mk pc (Thread.startByte t) (Thread.slots t) :: ts else ts)
              _ _ _ ?_ hr hresult
            split
            · exact (allThreads_cons _ _ _).mpr ⟨thread_at_target hins dt, hts⟩
            · exact hts
          | charClass rs pc =>
            have dt := dataOf (by intro h; cases h)
            refine ih ts _ (if (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) then
              Thread.mk pc (Thread.startByte t) (Thread.slots t) :: revNext else revNext) _ hts ?_ hresult
            split
            · exact (allThreads_cons _ _ _).mpr ⟨thread_at_target hins dt, hr⟩
            · exact hr


private theorem search_captures (p : Program) (frames : Frames) (hc : CodeFits p.code frames)
    (he : Target p.size frames [] p.entry) (text : String) (start n : Nat) (hn : 0 < n)
    (positions pos : Nat) (seeds : List Thread) (best : Option Match) (steps : Nat) (m : Match)
    (hstart : start ≤ pos) (hpos : pos + positions ≤ text.length + 1)
    (hseeds : AllThreads (ThreadFits text (offset text start) (offset text pos) n frames) seeds)
    (hbest : ∀ a, best = some a → MatchFits text (offset text start) n a)
    (h : (search p (decodeInput text) (Array.replicate (2*n) (-1)) positions pos seeds best steps).result =
      .ok (some m)) : MatchFits text (offset text start) n m := by
  induction positions generalizing pos seeds best steps with
  | zero =>
    rw [search.eq_1] at h
    exact hbest m (Except.ok.inj h)
  | succ k ih =>
    rw [search.eq_2] at h
    split at h
    · exact hbest m (Except.ok.inj h)
    · let here := Input.cursor (decodeInput text) pos
      let blank := Array.replicate (2*n) (-1 : Int)
      let seeded := if best.isSome then seeds else seeds ++ [Thread.mk p.entry (Cursor.byteIndex here) blank]
      have hp : pos ≤ text.length := by omega
      have hb : Cursor.byteIndex here = offset text pos := cursor_offset text hp
      have hs : AllThreads (ThreadFits text (offset text start) (Cursor.byteIndex here) n frames) seeded := by
        rw [hb]
        cases best with
        | some => exact hseeds
        | none =>
          intro t ht
          change t ∈ seeds ++ [Thread.mk p.entry (Cursor.byteIndex here) blank] at ht
          simp only [List.mem_append, List.mem_singleton] at ht
          rcases ht with h | rfl
          · exact hseeds t h
          · rw [hb]
            exact thread_at_target he ⟨⟨offset_mono text hstart, Nat.le_refl _, ⟨pos, hp, rfl⟩⟩,
              slots_blank text (offset text pos) n⟩
      dsimp only at h
      cases hres : PositionReport.result
          (advance p here (positionBudget p) seeded (Array.replicate p.size false) [] steps) with
      | error err =>
        rw [hres] at h
        cases h
      | ok ans =>
        obtain ⟨m', next⟩ := ans
        rw [hres] at h
        obtain ⟨hnext, hm'⟩ := advance_captures p frames hc text (offset text start) n hn here hp hb
          (positionBudget p) seeded (Array.replicate p.size false) [] steps m' next
          hs (by simp [AllThreads]) hres
        apply ih (pos + 1) next (m'.or best) _ (by omega) (by omega) ?_ ?_ h
        · intro t ht
          exact (hnext t ht).widen (hb.symm ▸ offset_mono text (Nat.le_succ pos))
        · intro a ha
          cases m' with
          | none => exact hbest a ha
          | some => exact hm' a ha

private theorem names_size (r : Regexp) : (compile r).subexpNames.size = r.numSubexp + 1 := by
  have hf (caps : List (Nat × String)) (names : Array String) :
      (caps.foldl (fun names (i, name) => if i == 0 then names else names.set! i name) names).size = names.size := by
    induction caps generalizing names with
    | nil => rfl
    | cons cap cs ih =>
      obtain ⟨i, name⟩ := cap
      rw [List.foldl_cons, ih]
      change (if i == 0 then names else names.set! i name).size = names.size
      split <;> simp
  change r.subexpNames.size = r.numSubexp + 1
  simp only [Regexp.subexpNames, hf, Array.size_replicate, Regexp.numSubexp]

private theorem captureSpan_of_slots {m : Match} {i a b : Nat}
    (ha : m.slots[2*i]? = some (Int.ofNat a)) (hb : m.slots[2*i+1]? = some (Int.ofNat b)) :
    m.captureSpan i = some (a, b) := by
  simp [Match.captureSpan, ha, hb]

/-- Participating groups are complete UTF-8 byte spans within the search and match bounds. -/
theorem pikevm_captures_well_formed (r : Regexp) (input : String) (start : Nat) (m : Match)
    (hStart : start ≤ input.length) (h : (pikeSearch (compile r) input start).result = .ok (some m)) :
    let offset (k : Nat) := (String.ofList (input.toList.take k)).utf8ByteSize
    let boundary (x : Nat) := ∃ k, k ≤ input.length ∧ x = offset k
    m.startByte ≤ m.endByte ∧ m.endByte ≤ input.utf8ByteSize ∧
    m.endRune ≤ input.length ∧ m.endByte = offset m.endRune ∧
    offset start ≤ m.startByte ∧ boundary m.startByte ∧
    m.slots.size = 2 * (r.numSubexp + 1) ∧
    m.captureSpan 0 = some (m.startByte, m.endByte) ∧
    ∀ i, i ≤ r.numSubexp →
      (m.slots[2*i]? = some (-1) ∧ m.slots[2*i + 1]? = some (-1)) ∨
      ∃ a b, m.captureSpan i = some (a, b) ∧ m.startByte ≤ a ∧ a ≤ b ∧ b ≤ m.endByte ∧
        boundary a ∧ boundary b := by
  obtain ⟨frames, hc, he⟩ := compiled_code_fits r
  let p := compile r
  let n := p.subexpNames.size
  have hn : n = r.numSubexp + 1 := names_size r
  let positions := (Input.runes (decodeInput input)).size + 1 - start
  have hp : start + positions ≤ input.length + 1 := by
    simp only [positions, (decode_correct input).1, List.size_toArray, String.length_toList]
    omega
  have hm := search_captures p frames hc he input start n (by omega) positions start [] none 0 m
    (Nat.le_refl _) hp (by simp [AllThreads]) (by simp) h
  have hend := offset_mono input hm.endRune
  rw [offset_end, ← hm.endByte] at hend
  refine ⟨hm.startRange.upper, hend, hm.endRune, hm.endByte, hm.startRange.lower, hm.startRange.boundary,
    hm.slotCount.trans (congrArg (2 * ·) hn), captureSpan_of_slots hm.rootStart hm.rootEnd, ?_⟩
  intro i hi
  rcases hm.groups i (by omega) with hblank | ⟨a, b, ha, hb, hleft, hright, hab⟩
  · exact Or.inl hblank
  · exact Or.inr ⟨a, b, captureSpan_of_slots ha hb, hleft.lower, hab, hright.upper, hleft.boundary, hright.boundary⟩

-- A rune-consuming path carries an open capture across a multibyte boundary.
private theorem reachable_pikevm_invariants :
    let r := Regexp.capture 1 "x" (.literal false [233])
    let p := compile r
    let text := "éé!"
    let input := decodeInput text
    let here := Input.cursor input 1
    let seen := Array.replicate p.size false
    let seed := Thread.mk p.entry 2 #[-1, -1, -1, -1]
    let active := Thread.mk 2 2 #[-1, -1, 2, -1]
    let first := advance p here (positionBudget p) [seed] seen [] 0
    let found : Match := ⟨2, 4, 2, #[2, 4, 2, 4]⟩
    (Input.offsets input)[1]? = some 2 ∧ (Input.offsets input)[2]? = some 4 ∧
      [seed].length + 2 * fresh seen ≤ positionBudget p ∧ fresh seen ≤ p.size ∧
      PositionReport.result first = .ok (none, [active]) ∧ PositionReport.steps first = 2 ∧
      (pikeSearch p text 1).result = .ok (some found) ∧ (pikeSearch p text 1).steps = 4 ∧
      ∃ frames, CodeFits p.code frames ∧ Target p.size frames [] p.entry ∧ frames 2 = [1] ∧
        ThreadFits text 2 2 2 frames active ∧ MatchFits text 2 2 found := by
  intro r p text input here seen seed active first found
  have hoff1 : offset text 1 = 2 := by dsimp only [text]; rfl
  have hoff2 : offset text 2 = 4 := by dsimp only [text]; rfl
  have hcursor : Cursor.byteIndex here = offset text 1 := cursor_offset text (by decide)
  have hfirst : first = PositionReport.mk (.ok (none, [active])) 2 := by
    dsimp only [first, here, input, text, seen, seed, active, p, r]
    rfl
  have hrun : pikeSearch p text 1 = ⟨.ok (some found), 4⟩ := by
    dsimp only [p, r, text, found]
    rfl
  have hfound := congrArg SearchReport.result hrun
  obtain ⟨frames, hc, he⟩ := compiled_code_fits r
  refine ⟨((decode_correct text).2 1 (by decide)).trans (congrArg some hoff1),
    ((decode_correct text).2 2 (by decide)).trans (congrArg some hoff2),
    by dsimp only [seed, seen, p, r]; decide, by dsimp only [seen, p, r]; decide,
    congrArg PositionReport.result hfirst, congrArg PositionReport.steps hfirst,
    hfound, congrArg SearchReport.steps hrun, frames, hc, he, ?_, ?_, ?_⟩
  · have hclose := hc.inst 2 (.save 3 1) (by rfl)
    have haccept : frames 1 = [] := hc.inst 1 .accept (by rfl)
    rcases hclose with ⟨i, heven, _⟩ | ⟨i, parent, hodd, hframe, hnext⟩
    · omega
    · have hi : i = 1 := by omega
      have hp : frames 1 = parent := hnext.2.resolve_left (by decide)
      rw [hframe, ← hp, haccept, hi]
  · have hseed : ThreadFits text 2 2 2 frames seed :=
      thread_at_target he ⟨⟨by decide, by decide, ⟨1, by decide, hoff1.symm⟩⟩, slots_blank text 2 2⟩
    have hbyte := hcursor.trans hoff1
    have hp : AllThreads (ThreadFits text 2 (Cursor.byteIndex here) 2 frames) [seed] := by
      rw [hbyte]
      simpa [AllThreads] using hseed
    have hnext := (advance_captures p frames hc text 2 2 (by decide) here (by decide) hcursor
      (positionBudget p) [seed] seen [] 0 none [active] hp
      (by simp [AllThreads]) (congrArg PositionReport.result hfirst)).1
    rw [hbyte] at hnext
    exact hnext active (by simp)
  · have hpositions : (Input.runes (decodeInput text)).size + 1 - 1 = 3 := by
      rw [(decode_correct text).1, List.size_toArray, String.length_toList]
      dsimp only [text]
      rfl
    have hcount : p.subexpNames.size = 2 := by
      change (compile r).subexpNames.size = 2
      rw [names_size r]
      dsimp only [r]
      rfl
    have hmatch : (search p (decodeInput text) (Array.replicate (2*2) (-1)) 3 1 [] none 0).result =
        .ok (some found) := by
      simpa only [pikeSearch, searchFrom, hpositions, hcount] using hfound
    simpa only [hoff1] using (search_captures p frames hc he text 1 2 (by decide) 3 1 [] none 0 found
      (by decide) (by decide) (by simp [AllThreads]) (by simp) hmatch)

#print axioms pikevm_captures_well_formed

end GoRegexSpec.Proofs

import Lean
import GoRegexSpec.PikeVM
import GoRegexSpec.Proofs.PikeVMProofs

namespace GoRegexSpec.Proofs

open Lean Elab Command

-- Use the frozen compiler's private definitions rather than recopying them.
local elab "frozen" m:ident ns:ident "[" ids:ident,* "]" : command => do
  let root := Name.num (`_private ++ m.getId) 0 ++ ns.getId
  for n in ids.getElems do
    let real := root ++ n.getId
    unless (← getEnv).contains real do throwErrorAt n "Unknown frozen declaration {real}"
    modifyScope fun scope => { scope with openDecls := OpenDecl.explicit n.getId real :: scope.openDecls }

frozen GoRegexSpec.PikeVM GoRegexSpec [Core, Core.empty, Core.fail, Core.literal, Core.charClass,
  Core.emptyWidth, Core.capture, Core.concat, Core.alternate, Core.star, Core.plus, Core.quest,
  Unary, Unary.star, Unary.plus, Unary.quest, unary, lower, lowerList, lowerRepeat, nullable,
  nullableAll, nullableAny]
frozen GoRegexSpec.Syntax GoRegexSpec.Regexp [capturesList, rewriteZeroCountsList, zeroCaptureInventory]

private theorem inventory_captures (caps : List (Nat × String)) :
    capturesList (caps.map (fun (i, name) => Regexp.capture i name .empty)) = caps := by
  induction caps with
  | nil => rfl
  | cons cap rest ih =>
    obtain ⟨i, name⟩ := cap
    simp [capturesList, Regexp.captures, ih]

private theorem zeroInventory_captures (caps : List (Nat × String)) :
    (zeroCaptureInventory caps).captures = caps := by
  simp [zeroCaptureInventory, Regexp.captures, capturesList, inventory_captures]

mutual
private theorem rewrite_captures (r : Regexp) : r.rewriteZeroCounts.captures = r.captures := by
  cases r with
  | capture i name body => simp [Regexp.rewriteZeroCounts, Regexp.captures, rewrite_captures body]
  | concat parts | alternate parts =>
    simp [Regexp.rewriteZeroCounts, Regexp.captures, rewrite_capturesList parts]
  | star body lazy | plus body lazy | quest body lazy =>
    simp [Regexp.rewriteZeroCounts, Regexp.captures, rewrite_captures body]
  | rep body lo hi lazy =>
    cases lo <;> cases hi with
    | none => simp [Regexp.rewriteZeroCounts, Regexp.captures, rewrite_captures body]
    | some hi =>
      cases hi <;> simp [Regexp.rewriteZeroCounts, Regexp.captures, rewrite_captures body] <;>
        split <;> simp [Regexp.captures, zeroInventory_captures]
  | _ => rfl
termination_by structural r

private theorem rewrite_capturesList (rs : List Regexp) :
    capturesList (rewriteZeroCountsList rs) = capturesList rs := by
  cases rs with
  | nil => rfl
  | cons r rs =>
    simp [rewriteZeroCountsList, capturesList, rewrite_captures r, rewrite_capturesList rs]
termination_by structural rs
end

private def inventoryBody (caps : List (Nat × String)) : List Core :=
  Core.charClass [] :: caps.map (fun cap => Core.capture cap.1 Core.empty)

private theorem lower_inventoryBodies (caps : List (Nat × String)) :
    lowerList (caps.map (fun (i, name) => Regexp.capture i name .empty)) =
      caps.map (fun cap => Core.capture cap.1 Core.empty) := by
  induction caps with
  | nil => rfl
  | cons cap caps ih =>
    obtain ⟨i, name⟩ := cap
    simp [lowerList, lower, ih]

private theorem lower_inventory (caps : List (Nat × String)) :
    lower (zeroCaptureInventory caps) = Core.alternate [Core.empty, Core.concat (inventoryBody caps)] := by
  simp [zeroCaptureInventory, lower, lowerList, inventoryBody, lower_inventoryBodies, CharClass.normalize]

-- These are the only extra fragments introduced in place of an empty lowered node.
private inductive Silent : Core → Prop where
  | empty : Silent Core.empty
  | inventory (caps) : Silent (Core.alternate [Core.empty, Core.concat (inventoryBody caps)])
  | star : Silent b → Silent (Core.star b lazy)
  | plus : Silent b → Silent (Core.plus b lazy)
  | quest : Silent b → Silent (Core.quest b lazy)

private theorem silent_nullable (h : Silent b) : nullable b = true := by
  induction h with
  | inventory caps => simp [nullable, nullableAny]
  | plus _ ih => simpa [nullable] using ih
  | _ => rfl

private theorem silent_unary (h : Silent b) : Silent (unary op lazy b) := by
  cases h <;> cases op <;> simp [unary] <;>
    first
    | solve | repeat (first | assumption | constructor)
    | split <;> repeat (first | assumption | constructor)

mutual
private inductive SameCore : Core → Core → Prop where
  | empty : Silent b → SameCore Core.empty b
  | fail : SameCore Core.fail Core.fail
  | literal : SameCore (Core.literal f rs) (Core.literal f rs)
  | charClass : SameCore (Core.charClass rs) (Core.charClass rs)
  | emptyWidth : SameCore (Core.emptyWidth kind) (Core.emptyWidth kind)
  | capture : SameCore a b → SameCore (Core.capture i a) (Core.capture i b)
  | concat : SameCores as bs → SameCore (Core.concat as) (Core.concat bs)
  | alternate : SameCores as bs → SameCore (Core.alternate as) (Core.alternate bs)
  | star : SameCore a b → SameCore (Core.star a lazy) (Core.star b lazy)
  | plus : SameCore a b → SameCore (Core.plus a lazy) (Core.plus b lazy)
  | quest : SameCore a b → SameCore (Core.quest a lazy) (Core.quest b lazy)

private inductive SameCores : List Core → List Core → Prop where
  | nil : SameCores [] []
  | cons : SameCore a b → SameCores as bs → SameCores (a :: as) (b :: bs)
end

mutual
private theorem same_nullable (h : SameCore a b) : nullable a = nullable b := by
  cases h with
  | empty h => exact (silent_nullable h).symm
  | capture h | plus h => simpa [nullable] using same_nullable h
  | concat h => simpa [nullable] using (same_nullables h).1
  | alternate h => simpa [nullable] using (same_nullables h).2
  | _ => rfl
termination_by sizeOf a
decreasing_by all_goals simp_wf <;> omega

private theorem same_nullables (h : SameCores as bs) :
    nullableAll as = nullableAll bs ∧ nullableAny as = nullableAny bs := by
  cases h with
  | nil => exact ⟨rfl, rfl⟩
  | cons h hs =>
    obtain ⟨ha, hb⟩ := same_nullables hs
    simp [nullableAll, nullableAny, same_nullable h, ha, hb]
termination_by sizeOf as
decreasing_by all_goals simp_wf; omega
end

private theorem same_unary (h : SameCore a b) : SameCore (unary op lazy a) (unary op lazy b) := by
  cases h with
  | empty h =>
    cases op <;> exact .empty (silent_unary h)
  | _ =>
    cases op <;> simp [unary] <;>
      first | solve | constructor; constructor; assumption | constructor; constructor
            | split <;> (first | constructor; assumption | constructor; constructor; assumption)

private theorem same_replicate (n : Nat) (h : SameCore a b) :
    SameCores (List.replicate n a) (List.replicate n b) := by
  induction n with
  | zero => exact .nil
  | succ n ih => simpa only [List.replicate_succ] using SameCores.cons h ih

private theorem same_append (h : SameCores as bs) (k : SameCores cs ds) :
    SameCores (as ++ cs) (bs ++ ds) := by
  cases h with
  | nil => exact k
  | cons h hs => exact .cons h (same_append hs k)
termination_by as.length
decreasing_by simp_wf <;> omega

private theorem same_repeat (h : SameCore a b) (lo : Nat) (hi : Option Nat) (lazy : Bool) :
    SameCore (lowerRepeat a lo hi lazy) (lowerRepeat b lo hi lazy) := by
  cases hi with
  | none =>
    rcases lo with _ | _ | lo
    · exact same_unary h (op := Unary.star)
    · exact same_unary h (op := Unary.plus)
    · exact .concat (same_append (same_replicate _ h) (.cons (same_unary h (op := Unary.plus)) .nil))
  | some hi =>
    simp only [lowerRepeat]
    split
    · exact .fail
    split
    · exact .empty .empty
    split
    · exact h
    split
    · exact .concat (same_replicate _ h)
    have opts (n : Nat) :
        SameCore (n.repeat (fun rest => unary Unary.quest lazy (Core.concat [a, rest])) (unary Unary.quest lazy a))
          (n.repeat (fun rest => unary Unary.quest lazy (Core.concat [b, rest])) (unary Unary.quest lazy b)) := by
      induction n with
      | zero => exact same_unary h
      | succ n ih =>
        simp only [Nat.repeat.eq_2]
        exact same_unary (.concat (.cons h (.cons ih .nil)))
    split
    · exact opts _
    · exact .concat (same_append (same_replicate _ h) (.cons (opts _) .nil))

mutual
private theorem rewrite_lower (r : Regexp) : SameCore (lower r) (lower r.rewriteZeroCounts) := by
  cases r with
  | capture i name body =>
    simp only [Regexp.rewriteZeroCounts, lower]
    exact .capture (rewrite_lower body)
  | concat parts =>
    simp only [Regexp.rewriteZeroCounts, lower]
    exact .concat (rewrite_lowerList parts)
  | alternate parts =>
    simp only [Regexp.rewriteZeroCounts, lower]
    exact .alternate (rewrite_lowerList parts)
  | star body lazy | plus body lazy | quest body lazy =>
    simp only [Regexp.rewriteZeroCounts, lower]
    exact same_unary (rewrite_lower body)
  | rep body lo hi lazy =>
    cases lo <;> cases hi with
    | none =>
      simp only [Regexp.rewriteZeroCounts, lower]
      exact same_repeat (rewrite_lower body) _ _ _
    | some hi =>
      cases hi <;> simp only [Regexp.rewriteZeroCounts, lower] <;>
        first | exact same_repeat (rewrite_lower body) _ _ _
              | split
                · exact .empty .empty
                · rw [lower_inventory]
                  exact .empty (.inventory _)
  | empty => exact .empty .empty
  | noMatch => exact .fail
  | literal => exact .literal
  | charClass => exact .charClass
  | emptyWidth => exact .emptyWidth
termination_by structural r

private theorem rewrite_lowerList (rs : List Regexp) :
    SameCores (lowerList rs) (lowerList (rewriteZeroCountsList rs)) := by
  cases rs with
  | nil => exact .nil
  | cons r rs =>
    simp only [lowerList, rewriteZeroCountsList]
    exact .cons (rewrite_lower r) (rewrite_lowerList rs)
termination_by structural rs
end

-- A rewritten instruction is live at rank zero, a detour at positive rank,
-- an empty character class, or unreachable behind an empty character class.
private inductive Label where
  | dest (pc rank : Nat)
  | dead
  | junk

private def To (labels : Array Label) (q p : Nat) : Prop :=
  ∃ rank, labels[q]? = some (.dest p rank)

private def Extends (labels new : Array Label) : Prop :=
  ∀ ⦃q : Nat⦄ ⦃l : Label⦄, labels[q]? = some l → new[q]? = some l

private theorem Extends.refl (labels : Array Label) : Extends labels labels := by intro q l h; exact h

private theorem Extends.trans (h : Extends a b) (k : Extends b c) : Extends a c := by
  intro q l e
  exact k (h e)

private theorem index_lt_of_at {xs : Array α} (h : xs[i]? = some a) : i < xs.size :=
  (Array.getElem?_eq_some_iff.mp h).choose

private theorem Extends.push (labels : Array Label) (l : Label) : Extends labels (labels.push l) := by
  intro q a h
  have hq := index_lt_of_at h
  simpa [Array.getElem?_push, show q ≠ labels.size by omega] using h

private theorem push_at {xs : Array α} (hx : (xs.push a)[q]? = some l) :
    (q = xs.size ∧ l = a) ∨ xs[q]? = some l := by
  simp only [Array.getElem?_push] at hx
  split at hx
  · exact .inl ⟨‹_›, (Option.some.inj hx).symm⟩
  · exact .inr hx

private theorem To.extend (h : To labels q p) (he : Extends labels new) : To new q p :=
  ⟨h.choose, he h.choose_spec⟩

private inductive SameInst (labels : Array Label) : Inst → Inst → Prop where
  | fail : SameInst labels .fail .fail
  | accept : SameInst labels .accept .accept
  | charClass : To labels q p → SameInst labels (.charClass rs p) (.charClass rs q)
  | emptyWidth : To labels q p → SameInst labels (.emptyWidth k p) (.emptyWidth k q)
  | save : To labels q p → SameInst labels (.save i p) (.save i q)
  | split : To labels a' a → To labels b' b → SameInst labels (.split a b) (.split a' b')

private theorem SameInst.extend (h : SameInst labels a b) (he : Extends labels new) : SameInst new a b := by
  cases h <;> constructor <;> apply To.extend ‹_› he

private def InRoute (labels : Array Label) (p q : Nat) : Prop :=
  To labels q p ∨ labels[q]? = some .dead

private def Closer (labels : Array Label) (p rank q : Nat) : Prop :=
  ∃ r, r < rank ∧ labels[q]? = some (.dest p r)

private def Detour (labels : Array Label) (p rank : Nat) : Inst → Prop
  | .split a b => InRoute labels p a ∧ InRoute labels p b ∧ (Closer labels p rank a ∨ Closer labels p rank b)
  | _ => False

private theorem InRoute.extend (h : InRoute labels p q) (he : Extends labels new) : InRoute new p q :=
  h.elim (fun h => .inl (h.extend he)) (fun h => .inr (he h))

private theorem Closer.extend (h : Closer labels p rank q) (he : Extends labels new) : Closer new p rank q := by
  obtain ⟨r, hr, hq⟩ := h
  exact ⟨r, hr, he hq⟩

private theorem Detour.extend (h : Detour labels p rank i) (he : Extends labels new) : Detour new p rank i := by
  cases i with
  | split a b => exact ⟨h.1.extend he, h.2.1.extend he,
      h.2.2.elim (fun h => .inl (h.extend he)) (fun h => .inr (h.extend he))⟩
  | _ => exact False.elim h

private structure Linked (c d : Array Inst) (labels : Array Label) (holes : List Nat) : Prop where
  size : labels.size = d.size
  zero : labels[0]? = some (.dest 0 0)
  bound : ∀ ⦃q p rank : Nat⦄, labels[q]? = some (.dest p rank) → p < c.size
  unique : ∀ ⦃q q' p : Nat⦄, labels[q]? = some (.dest p 0) → labels[q']? = some (.dest p 0) → q = q'
  live : ∀ ⦃q p : Nat⦄, labels[q]? = some (.dest p 0) →
    ∃ i j, c[p]? = some i ∧ d[q]? = some j ∧ SameInst labels i j
  pass : ∀ ⦃q p rank : Nat⦄, labels[q]? = some (.dest p (rank + 1)) → q ∉ holes →
    ∃ i, d[q]? = some i ∧ Detour labels p (rank + 1) i
  dead : ∀ ⦃q : Nat⦄, labels[q]? = some .dead → ∃ k : Nat, d[q]? = some (.charClass [] k)

private theorem Linked.zero_to (h : Linked c d labels holes) : To labels 0 0 := ⟨0, h.zero⟩

private theorem Linked.right_lt (h : Linked c d labels holes) (ht : labels[q]? = some a) : q < d.size := by
  rw [← h.size]
  exact index_lt_of_at ht

private theorem Linked.append_live (h : Linked c d labels holes) (hi : SameInst labels i j) :
    Linked (c.push i) (d.push j) (labels.push (.dest c.size 0)) holes := by
  have he := Extends.push labels (.dest c.size 0)
  have right {q : Nat} {a : Label} (hl : labels[q]? = some a) : (d.push j)[q]? = d[q]? := by
    have hq := h.right_lt hl
    simp [Array.getElem?_push, show q ≠ d.size by omega]
  have left {q p r : Nat} (hl : labels[q]? = some (.dest p r)) : (c.push i)[p]? = c[p]? := by
    have hp := h.bound hl
    simp [Array.getElem?_push, show p ≠ c.size by omega]
  constructor
  · simpa using h.size
  · exact he h.zero
  · intro q p r hl
    rcases push_at hl with ⟨_, hl⟩ | hl
    · simp only [Label.dest.injEq] at hl
      simp [hl.1]
    · have hp := h.bound hl
      simp; omega
  · intro q q' p ha hb
    rcases push_at ha with ⟨hqa, ha⟩ | ha <;> rcases push_at hb with ⟨hqb, hb⟩ | hb
    · exact hqa.trans hqb.symm
    · have hb' := h.bound hb
      simp only [Label.dest.injEq] at ha
      omega
    · have ha' := h.bound ha
      simp only [Label.dest.injEq] at hb
      omega
    · exact h.unique ha hb
  · intro q p hl
    rcases push_at hl with ⟨hq, hp⟩ | hl
    · simp only [Label.dest.injEq] at hp
      exact ⟨i, j, by simp [hp.1], by simp [hq, h.size], hi.extend he⟩
    · obtain ⟨i', j', hl', hr', hij⟩ := h.live hl
      exact ⟨i', j', (left hl).trans hl', (right hl).trans hr', hij.extend he⟩
  · intro q p rank hl hh
    rcases push_at hl with ⟨_, hbad⟩ | hl
    · simp at hbad
    · obtain ⟨j', hj, hd⟩ := h.pass hl hh
      exact ⟨j', (right hl).trans hj, hd.extend he⟩
  · intro q hl
    rcases push_at hl with ⟨_, hbad⟩ | hl
    · cases hbad
    · obtain ⟨k, hj⟩ := h.dead hl
      exact ⟨k, (right hl).trans hj⟩

private theorem Linked.append_only (h : Linked c d labels holes) (lab : Label) (i : Inst)
    (bound : ∀ ⦃pc rank⦄, lab = .dest pc rank → pc < c.size)
    (inactive : ∀ pc, lab ≠ .dest pc 0)
    (pass : ∀ ⦃pc rank⦄, lab = .dest pc (rank + 1) → d.size ∉ holes → Detour labels pc (rank + 1) i)
    (dead : lab = .dead → ∃ k, i = .charClass [] k) :
    Linked c (d.push i) (labels.push lab) holes := by
  have he := Extends.push labels lab
  have right {q : Nat} {a : Label} (hl : labels[q]? = some a) : (d.push i)[q]? = d[q]? := by
    have hq := h.right_lt hl
    simp [Array.getElem?_push, show q ≠ d.size by omega]
  have oldlive {q pc : Nat} (ht : (labels.push lab)[q]? = some (.dest pc 0)) : labels[q]? = some (.dest pc 0) :=
    (push_at ht).resolve_left (fun ⟨_, h⟩ => inactive pc h.symm)
  constructor
  · simpa using h.size
  · exact he h.zero
  · intro q p rank hq
    exact (push_at hq).elim (fun ⟨_, h⟩ => bound h.symm) (fun hq => h.bound hq)
  · intro q q' p ha hb
    exact h.unique (oldlive ha) (oldlive hb)
  · intro q p hl
    obtain ⟨x, y, hx, hy, hxy⟩ := h.live (oldlive hl)
    exact ⟨x, y, hx, (right (oldlive hl)).trans hy, hxy.extend he⟩
  · intro q p rank hl hh
    rcases push_at hl with ⟨hq, hr⟩ | hl
    · rw [h.size] at hq
      refine ⟨i, by simp [hq], (pass hr.symm ?_).extend he⟩
      simpa [hq] using hh
    · obtain ⟨j, hj, hd⟩ := h.pass hl hh
      exact ⟨j, (right hl).trans hj, hd.extend he⟩
  · intro q hl
    rcases push_at hl with ⟨hq, hr⟩ | hl
    · obtain ⟨k, hk⟩ := dead hr.symm
      exact ⟨k, by simp [hq, h.size, hk]⟩
    · obtain ⟨k, hj⟩ := h.dead hl
      exact ⟨k, (right hl).trans hj⟩

frozen GoRegexSpec.PikeVM GoRegexSpec [compileCore, compileConcat, compileAlt, emit, patch, choice]

private theorem Linked.at_push (h : Linked c d labels holes) (l : Label) :
    (labels.push l)[d.size]? = some l := by
  rw [← h.size, Array.getElem?_push, ite_eq_left rfl]

private theorem Linked.append_junk (h : Linked c d labels holes) (i : Inst) :
    Linked c (d.push i) (labels.push .junk) holes :=
  h.append_only .junk i (by simp) (by simp) (by simp) (by simp)

private theorem Linked.append_dead (h : Linked c d labels holes) (k : Nat) :
    Linked c (d.push (.charClass [] k)) (labels.push .dead) holes :=
  h.append_only .dead _ (by simp) (by simp) (by simp) (fun _ => ⟨k, rfl⟩)

private theorem Linked.append_pass (h : Linked c d labels holes) (bound : p < c.size)
    (valid : Detour labels p (rank + 1) i) :
    Linked c (d.push i) (labels.push (.dest p (rank + 1))) holes := by
  apply h.append_only
  · intro pc r he
    cases he
    exact bound
  · simp
  · intro pc r he _
    cases he
    exact valid
  · simp

private theorem Linked.reserve (h : Linked c d labels holes) (bound : p < c.size) :
    Linked c (d.push .fail) (labels.push (.dest p (rank + 1))) (d.size :: holes) := by
  have hh : Linked c d labels (d.size :: holes) := { h with
    pass := by
      intro q pc rank ht hn
      exact h.pass ht (fun he => hn (List.mem_cons_of_mem _ he)) }
  apply hh.append_only
  · intro pc r he
    cases he
    exact bound
  · simp
  · intro _ _ _ hh
    exact False.elim (hh (by simp))
  · simp

private theorem at_set_eq {xs : Array α} (hi : i < xs.size) : (xs.set! i a)[i]? = some a := by
  simp [Array.set!, hi]

private theorem at_set_ne {xs : Array α} (hi : i ≠ j) : (xs.set! i a)[j]? = xs[j]? := by
  simp [Array.set!, hi]

private theorem Linked.close (h : Linked c d labels (q :: holes))
    (ht : labels[q]? = some (.dest p (rank + 1))) (hi : Detour labels p (rank + 1) i) :
    Linked c (d.set! q i) labels holes := by
  refine ⟨by simpa using h.size, h.zero, h.bound, h.unique, ?_, ?_, ?_⟩
  · intro q' p' hl
    have hn : q ≠ q' := by rintro rfl; simp [ht] at hl
    obtain ⟨x, y, hx, hy, hs⟩ := h.live hl
    exact ⟨x, y, hx, (at_set_ne hn).trans hy, hs⟩
  · intro q' p' r hl hh
    by_cases he : q = q'
    · subst q'
      have eq := Option.some.inj (ht.symm.trans hl)
      cases eq
      exact ⟨i, at_set_eq (h.right_lt ht), hi⟩
    · obtain ⟨j, hj, hdet⟩ := h.pass hl (by simp [Ne.symm he, hh])
      exact ⟨j, (at_set_ne he).trans hj, hdet⟩
  · intro q' hl
    have hn : q ≠ q' := by rintro rfl; simp [ht] at hl
    obtain ⟨k, hk⟩ := h.dead hl
    exact ⟨k, (at_set_ne hn).trans hk⟩

private theorem Linked.patch_live (h : Linked c d labels holes)
    (ht : labels[q]? = some (.dest p 0)) (hi : SameInst labels i j) :
    Linked (c.set! p i) (d.set! q j) labels holes := by
  refine ⟨by simpa using h.size, h.zero, by simpa using h.bound, h.unique, ?_, ?_, ?_⟩
  · intro q' p' ht'
    by_cases hp : p = p'
    · subst p'
      have hq := h.unique ht ht'
      subst q'
      exact ⟨i, j, at_set_eq (h.bound ht), at_set_eq (h.right_lt ht), hi⟩
    · have hq : q ≠ q' := by rintro rfl; simp [ht, hp] at ht'
      obtain ⟨x, y, hx, hy, hs⟩ := h.live ht'
      exact ⟨x, y, (at_set_ne hp).trans hx, (at_set_ne hq).trans hy, hs⟩
  · intro q' p' rank hl hh
    have hn : q ≠ q' := by rintro rfl; simp [ht] at hl
    obtain ⟨i', hi', hgate⟩ := h.pass hl hh
    exact ⟨i', (at_set_ne hn).trans hi', hgate⟩
  · intro q' hl
    have hn : q ≠ q' := by rintro rfl; simp [ht] at hl
    obtain ⟨k, hk⟩ := h.dead hl
    exact ⟨k, (at_set_ne hn).trans hk⟩

private theorem choice_same (lazy : Bool) (ha : To labels a' a) (hb : To labels b' b) :
    SameInst labels (choice lazy a b) (choice lazy a' b') := by
  cases lazy <;> simp [choice] <;> exact .split (by assumption) (by assumption)

private theorem choice_detour (lazy : Bool) (he : To labels entry pc)
    (hn : labels[next]? = some (.dest pc rank)) :
    Detour labels pc (rank + 1) (choice lazy entry next) := by
  have hc : Closer labels pc (rank + 1) next := ⟨rank, Nat.lt_succ_self _, hn⟩
  cases lazy
  · exact ⟨.inl he, .inl ⟨rank, hn⟩, .inr hc⟩
  · exact ⟨.inl ⟨rank, hn⟩, .inl he, .inl hc⟩

private def Assembled (labels : Array Label) (holes : List Nat) (left right : Nat × Array Inst) : Prop :=
  ∃ new, Extends labels new ∧ Linked left.2 right.2 new holes ∧ To new right.1 left.1

private theorem assemble_emit (h : Linked c d labels holes) (hi : SameInst labels i j) :
    Assembled labels holes ((emit i).run c) ((emit j).run d) :=
  ⟨_, Extends.push _ _, h.append_live hi, ⟨0, h.at_push _⟩⟩

private theorem linked_initial :
    Linked #[.fail, .accept] #[.fail, .accept] #[.dest 0 0, .dest 1 0] [] := by
  have at_two (q : Nat) (l : Label) (h : (#[.dest 0 0, .dest 1 0] : Array Label)[q]? = some l) :
      (q = 0 ∧ l = .dest 0 0) ∨ (q = 1 ∧ l = .dest 1 0) := by
    have hq := index_lt_of_at h
    change q < 2 at hq
    have hcases : q = 0 ∨ q = 1 := by omega
    rcases hcases with rfl | rfl
    · exact .inl ⟨rfl, (Option.some.inj h).symm⟩
    · exact .inr ⟨rfl, (Option.some.inj h).symm⟩
  constructor
  · rfl
  · rfl
  · intro q p rank h
    rcases at_two q _ h with ⟨_, he⟩ | ⟨_, he⟩ <;> cases he <;> decide
  · intro q q' p h h'
    rcases at_two q _ h with ⟨rfl, he⟩ | ⟨rfl, he⟩ <;> cases he <;>
      rcases at_two q' _ h' with ⟨rfl, he⟩ | ⟨rfl, he⟩ <;> cases he <;> rfl
  · intro q p h
    rcases at_two q _ h with ⟨rfl, he⟩ | ⟨rfl, he⟩ <;> cases he
    · exact ⟨_, _, rfl, rfl, .fail⟩
    · exact ⟨_, _, rfl, rfl, .accept⟩
  · intro q p rank h
    rcases at_two q _ h with ⟨_, he⟩ | ⟨_, he⟩ <;> simp at he
  · intro q h
    rcases at_two q _ h with ⟨_, he⟩ | ⟨_, he⟩ <;> cases he

private theorem code_bind (f : StateM (Array Inst) α) (g : α → StateM (Array Inst) β) (c : Array Inst) :
    (f >>= g).run c = (g (f.run c).1).run (f.run c).2 := rfl

private theorem code_pure (a : α) (c : Array Inst) : (pure (f := StateM (Array Inst)) a).run c = (a, c) := rfl

private theorem code_emit (i : Inst) (c : Array Inst) : (emit i).run c = (c.size, c.push i) := rfl

private theorem code_patch (pc : Nat) (i : Inst) (c : Array Inst) :
    (patch pc i).run c = ((), c.set! pc i) := rfl

private theorem assemble_junk (h : Linked c d labels holes) (caps : List (Nat × String)) (next : Nat) :
    ∃ tags, Extends labels tags ∧ Linked c
      ((compileConcat next (caps.map (fun cap => Core.capture cap.1 Core.empty))).run d).2 tags holes := by
  induction caps generalizing d labels with
  | nil => exact ⟨labels, .refl _, h⟩
  | cons cap caps ih =>
    obtain ⟨l, he, h'⟩ := ih h
    refine ⟨_, he.trans ((Extends.push l .junk).trans (Extends.push _ .junk)), ?_⟩
    simp only [List.map_cons, compileConcat, compileCore, code_bind, code_pure, code_emit]
    exact (h'.append_junk _).append_junk _

private theorem assemble_silent (hs : Silent b) (h : Linked c d labels holes)
    (ht : labels[next]? = some (.dest pc rank)) :
    Assembled labels holes (pc, c) ((compileCore next b).run d) := by
  induction hs generalizing d next labels holes rank with
  | empty => exact ⟨labels, .refl _, h, ⟨rank, ht⟩⟩
  | inventory caps =>
    obtain ⟨l, he, h'⟩ := assemble_junk h caps next
    let tail := (compileConcat next (caps.map (fun cap => Core.capture cap.1 Core.empty))).run d
    change Linked c tail.2 l holes at h'
    have hd := h'.append_dead tail.1
    have he' := he.trans (Extends.push l .dead)
    have hd' : Detour (l.push .dead) pc (rank + 1) (.split next tail.2.size) :=
      ⟨.inl ⟨rank, he' ht⟩, .inr (h'.at_push _), .inl ⟨rank, Nat.lt_succ_self _, he' ht⟩⟩
    simp only [inventoryBody, compileCore, compileAlt, compileConcat, code_bind, code_pure, code_emit]
    exact ⟨_, he'.trans (Extends.push _ _), hd.append_pass (h.bound ht) hd', ⟨rank + 1, hd.at_push _⟩⟩
  | @quest b lazy hs ih =>
    obtain ⟨l, he, h', ht'⟩ := ih h ht
    have hg := choice_detour lazy ht' (he ht)
    simp only [compileCore, code_bind, code_emit]
    exact ⟨_, he.trans (Extends.push _ _), h'.append_pass (h.bound ht) hg, ⟨rank + 1, h'.at_push _⟩⟩
  | @star b lazy hs ih =>
    have h' := h.reserve (rank := rank) (h.bound ht)
    have hloop := h.at_push (.dest pc (rank + 1))
    obtain ⟨l, he, h'', ht'⟩ := ih h' hloop
    have he' := (Extends.push labels (.dest pc (rank + 1))).trans he
    have hg := choice_detour lazy ht' (he' ht)
    have hclosed := h''.close (he hloop) hg
    simp only [compileCore, code_bind, code_emit, code_patch, silent_nullable hs, ↓reduceIte]
    exact ⟨_, he'.trans (Extends.push _ _), hclosed.append_pass (h.bound ht) hg,
      ⟨rank + 1, hclosed.at_push _⟩⟩
  | @plus b lazy hs ih =>
    have h' := h.reserve (rank := rank) (h.bound ht)
    have hloop := h.at_push (.dest pc (rank + 1))
    obtain ⟨l, he, h'', ht'⟩ := ih h' hloop
    have he' := (Extends.push labels (.dest pc (rank + 1))).trans he
    have hg := choice_detour lazy ht' (he' ht)
    simp only [compileCore, code_bind, code_emit, code_patch, code_pure]
    exact ⟨_, he', h''.close (he hloop) hg, ht'⟩

private def literalInst (f : Bool) (pc : Nat) (r : UInt32) : Inst :=
  .charClass (if f then CharClass.foldRune r else CharClass.singleton r) pc

private theorem assemble_literal (h : Linked c d labels holes) (ht : To labels q p) (f : Bool) (rs : List UInt32) :
    Assembled labels holes ((rs.foldlM (fun pc r => emit (literalInst f pc r)) p).run c)
      ((rs.foldlM (fun pc r => emit (literalInst f pc r)) q).run d) := by
  induction rs generalizing c d labels q p with
  | nil => exact ⟨labels, .refl _, h, ht⟩
  | cons r rs ih =>
    have hr : SameInst labels (literalInst f p r) (literalInst f q r) := .charClass ht
    obtain ⟨l, he, h', ht'⟩ := assemble_emit h hr
    obtain ⟨l', he', h'', ht''⟩ := ih h' ht'
    simp only [List.foldlM_cons, code_bind]
    exact ⟨l', he.trans he', h'', ht''⟩

mutual
private theorem assemble_core (hs : SameCore a b) (h : Linked c d labels holes) (ht : To labels q p) :
    Assembled labels holes ((compileCore p a).run c) ((compileCore q b).run d) := by
  cases hs with
  | empty hs => obtain ⟨_, ht⟩ := ht; exact assemble_silent hs h ht
  | fail => exact ⟨labels, .refl _, h, h.zero_to⟩
  | literal => exact assemble_literal h ht _ _
  | charClass => exact assemble_emit h (.charClass ht)
  | emptyWidth => exact assemble_emit h (.emptyWidth ht)
  | @capture a b i hs =>
    have hc : SameInst labels (.save (2*i+1) p) (.save (2*i+1) q) := .save ht
    obtain ⟨l, he, h', ht'⟩ := assemble_emit h hc
    obtain ⟨l', he', h'', ht''⟩ := assemble_core hs h' ht'
    have ho : SameInst l' (.save (2*i) _) (.save (2*i) _) := .save ht''
    obtain ⟨l'', he'', h''', ht'''⟩ := assemble_emit h'' ho
    simp only [compileCore, code_bind]
    exact ⟨l'', he.trans (he'.trans he''), h''', ht'''⟩
  | concat hs => exact assemble_concat hs h ht
  | alternate hs => exact assemble_alt hs h ht
  | @quest a b lazy hs =>
    obtain ⟨l, he, h', ht'⟩ := assemble_core hs h ht
    obtain ⟨l', he', h'', ht''⟩ := assemble_emit h' (choice_same lazy ht' (ht.extend he))
    simp only [compileCore, code_bind]
    exact ⟨l', he.trans he', h'', ht''⟩
  | @star a b lazy hs =>
    have hloop := h.at_push (.dest c.size 0)
    have he := Extends.push labels (.dest c.size 0)
    obtain ⟨l, he', h', ht'⟩ := assemble_core hs (h.append_live SameInst.fail) (⟨0, hloop⟩ : To _ _ _)
    have he'' := he.trans he'
    have hc := choice_same lazy ht' (ht.extend he'')
    have hpatched := h'.patch_live (he' hloop) hc
    simp only [compileCore, code_bind, code_emit, code_patch, same_nullable hs]
    split
    · obtain ⟨l', hx, hy, hz⟩ := assemble_emit hpatched hc
      exact ⟨l', he''.trans hx, hy, hz⟩
    · exact ⟨l, he'', hpatched, ⟨0, he' hloop⟩⟩
  | @plus a b lazy hs =>
    have hloop := h.at_push (.dest c.size 0)
    have he := Extends.push labels (.dest c.size 0)
    obtain ⟨l, he', h', ht'⟩ := assemble_core hs (h.append_live SameInst.fail) (⟨0, hloop⟩ : To _ _ _)
    have he'' := he.trans he'
    have hc := choice_same lazy ht' (ht.extend he'')
    simp only [compileCore, code_bind, code_emit, code_patch, code_pure]
    exact ⟨l, he'', h'.patch_live (he' hloop) hc, ht'⟩
termination_by sizeOf a
decreasing_by all_goals simp_wf <;> omega

private theorem assemble_concat (hs : SameCores as bs) (h : Linked c d labels holes) (ht : To labels q p) :
    Assembled labels holes ((compileConcat p as).run c) ((compileConcat q bs).run d) := by
  cases hs with
  | nil => exact ⟨labels, .refl _, h, ht⟩
  | cons hs hss =>
    obtain ⟨l, he, h', ht'⟩ := assemble_concat hss h ht
    obtain ⟨l', he', h'', ht''⟩ := assemble_core hs h' ht'
    simp only [compileConcat, code_bind]
    exact ⟨l', he.trans he', h'', ht''⟩
termination_by sizeOf as
decreasing_by all_goals simp_wf <;> omega

private theorem assemble_alt (hs : SameCores as bs) (h : Linked c d labels holes) (ht : To labels q p) :
    Assembled labels holes ((compileAlt p as).run c) ((compileAlt q bs).run d) := by
  cases hs with
  | nil => exact ⟨labels, .refl _, h, h.zero_to⟩
  | cons hs hss =>
    cases hss with
    | nil => exact assemble_core hs h ht
    | cons hb hbs =>
      obtain ⟨l, he, h', ht'⟩ := assemble_core hs h ht
      obtain ⟨l', he', h'', ht''⟩ := assemble_alt (.cons hb hbs) h' (ht.extend he)
      obtain ⟨l'', he'', h''', ht'''⟩ := assemble_emit h'' (.split (ht'.extend he') ht'')
      simp only [compileAlt, code_bind]
      exact ⟨l'', he.trans (he'.trans he''), h''', ht'''⟩
termination_by sizeOf as
decreasing_by all_goals simp_wf <;> omega
end

private theorem compile_linked (r : Regexp) :
    ∃ labels, Linked (compile r).code (compile r.rewriteZeroCounts).code labels [] ∧
      To labels (compile r.rewriteZeroCounts).entry (compile r).entry := by
  obtain ⟨labels, _, h, ht⟩ := assemble_core (rewrite_lower r) linked_initial (⟨0, rfl⟩ : To _ 1 1)
  refine ⟨labels, ?_⟩
  unfold compile
  generalize (compileCore 1 (lower r)).run #[.fail, .accept] = a at h ht ⊢
  generalize (compileCore 1 (lower r.rewriteZeroCounts)).run #[.fail, .accept] = b at h ht ⊢
  cases a
  cases b
  exact ⟨h, ht⟩

private theorem linked_loop_inventory :
    let r := Regexp.star (.rep (.capture 1 "z" .empty) 0 (some 0) false) false
    let p := compile r
    let q := compile r.rewriteZeroCounts
    p.size = 2 ∧ q.size = 8 ∧ ∃ labels, Linked p.code q.code labels [] ∧ To labels q.entry p.entry :=
  ⟨rfl, rfl, compile_linked _⟩

private theorem compile_rewrite_metadata (r : Regexp) :
    (compile r).subexpNames = (compile r.rewriteZeroCounts).subexpNames ∧
    (compile r).numSubexp = (compile r.rewriteZeroCounts).numSubexp := by
  have hn : (compile r).subexpNames = (compile r.rewriteZeroCounts).subexpNames := by
    change r.subexpNames = r.rewriteZeroCounts.subexpNames
    simp [Regexp.subexpNames, rewrite_captures]
  exact ⟨hn, by simp [Program.numSubexp, hn]⟩

frozen GoRegexSpec.PikeVM GoRegexSpec [Input, Input.cursor, Cursor, Cursor.byteIndex, Cursor.nextRune,
  Thread, Thread.mk, Thread.pc, Thread.startByte, Thread.slots, PositionReport.result, advance,
  advance.eq_1, advance.eq_2, advance.eq_3, assertion, search, search.eq_1, search.eq_2, searchFrom, decodeInput]
frozen GoRegexSpec.Proofs.PikeVMProofs GoRegexSpec.Proofs [compiled_code_fits, Frames, CodeFits, ValidPcs,
  validPcs_cons, fresh, advance_bounded]

private def Marked (seen : Array Bool) (pc : Nat) : Prop := seen[pc]? = some true

private theorem Marked.keep (h : Marked seen pc) (q : Nat) : Marked (seen.set! q true) pc := by
  by_cases he : q = pc
  · subst q
    exact at_set_eq (index_lt_of_at h)
  · unfold Marked
    rwa [at_set_ne he]

private def SeenLinked (labels : Array Label) (left right : Array Bool) : Prop :=
  ∀ ⦃q p rank⦄, labels[q]? = some (.dest p rank) →
    (Marked right q → Marked left p) ∧ (rank = 0 → Marked left p → Marked right q)

private def SeenOutside (labels : Array Label) (pc : Nat) (before after : Array Bool) : Prop :=
  ∀ ⦃q p rank : Nat⦄, labels[q]? = some (Label.dest p rank) → p ≠ pc → after[q]? = before[q]?

private theorem SeenOutside.mark (ht : InRoute labels pc q) :
    SeenOutside labels pc seen (seen.set! q true) := by
  intro x p rank hx hp
  apply at_set_ne
  rintro rfl
  rcases ht with ⟨r, hr⟩ | hd
  · simp [hr, Ne.symm hp] at hx
  · simp [hd] at hx

private theorem SeenLinked.consume {orig rew : Program} (h : Linked orig.code rew.code labels [])
    (hs : SeenLinked labels left right) (ho : SeenOutside labels pc right right')
    (ht : labels[q]? = some (.dest pc 0)) (hl : left.size = orig.size) (hr : right'.size = rew.size) :
    SeenLinked labels (left.set! pc true) (right'.set! q true) := by
  intro x p rank hx
  by_cases hp : p = pc
  · subst p
    have hm : Marked (left.set! pc true) pc := at_set_eq (hl ▸ h.bound ht)
    refine ⟨fun _ => hm, ?_⟩
    rintro rfl _
    obtain rfl := h.unique hx ht
    exact at_set_eq (hr ▸ h.right_lt hx)
  · have hq : q ≠ x := by rintro rfl; simp [ht, Ne.symm hp] at hx
    simpa only [Marked, at_set_ne (Ne.symm hp), at_set_ne hq, ho hx hp] using hs hx

private def Ignored (labels : Array Label) (seen : Array Bool) (q : Nat) : Prop :=
  labels[q]? = some .dead ∨ ∃ p, To labels q p ∧ Marked seen p

private theorem InRoute.ignored (h : InRoute labels p q) (hs : Marked seen p) : Ignored labels seen q :=
  h.elim (fun ht => .inr ⟨p, ht, hs⟩) Or.inl

private theorem SeenLinked.mark_ignored (h : SeenLinked labels left right) (ht : Ignored labels left q)
    : SeenLinked labels left (right.set! q true) := by
  intro x p rank hx
  by_cases he : q = x
  · subst x
    have hm : Marked left p := by
      rcases ht with hd | ⟨p', ⟨r, hr⟩, hm⟩
      · simp [hd] at hx
      · rw [(Label.dest.inj (Option.some.inj (hx.symm.trans hr))).1]
        exact hm
    exact ⟨fun _ => hm, fun he hp => ((h hx).2 he hp).keep q⟩
  · simpa only [Marked, at_set_ne he] using h hx

private def atPc (t : Thread) (pc : Nat) : Thread := Thread.mk pc (Thread.startByte t) (Thread.slots t)

private inductive ThreadLinked (labels : Array Label) : Thread → Thread → Prop where
  | mk (start : Nat) (slots : Array Int) (h : To labels q p) :
      ThreadLinked labels (Thread.mk p start slots) (Thread.mk q start slots)

private inductive ThreadsLinked (labels : Array Label) : List Thread → List Thread → Prop where
  | nil : ThreadsLinked labels [] []
  | cons : ThreadLinked labels t u → ThreadsLinked labels ts us →
      ThreadsLinked labels (t :: ts) (u :: us)

private theorem ThreadsLinked.append (h : ThreadsLinked labels ts us) (k : ThreadsLinked labels vs ws) :
    ThreadsLinked labels (ts ++ vs) (us ++ ws) := by
  induction h with
  | nil => exact k
  | cons h _ ih => exact .cons h ih

private theorem ThreadsLinked.reverse (h : ThreadsLinked labels ts us) :
    ThreadsLinked labels ts.reverse us.reverse := by
  induction h with
  | nil => exact .nil
  | cons h _ ih => simpa only [List.reverse_cons] using ih.append (.cons h .nil)

private theorem ThreadsLinked.valid {orig rew : Program} (hs : ThreadsLinked labels ts us)
    (h : Linked orig.code rew.code labels []) : ValidPcs orig ts ∧ ValidPcs rew us := by
  induction hs with
  | nil => simp [ValidPcs]
  | cons ht _ ih =>
    cases ht with
    | mk _ _ ht =>
      exact ⟨(validPcs_cons _ _ _).mpr ⟨h.bound ht.choose_spec, ih.1⟩,
        (validPcs_cons _ _ _).mpr ⟨h.right_lt ht.choose_spec, ih.2⟩⟩

-- Right-only paths are either dead or route to an already-visited original instruction.
private inductive PendingLinked (labels : Array Label) (seen : Array Bool) :
    List Thread → List Thread → Prop where
  | nil : PendingLinked labels seen [] []
  | cons : ThreadLinked labels t u → PendingLinked labels seen ts us →
      PendingLinked labels seen (t :: ts) (u :: us)
  | skip : Ignored labels seen (Thread.pc u) → PendingLinked labels seen ts us →
      PendingLinked labels seen ts (u :: us)

private theorem ThreadsLinked.pending (h : ThreadsLinked labels ts us) (seen : Array Bool) :
    PendingLinked labels seen ts us := by
  induction h with
  | nil => exact .nil
  | cons h _ ih => exact .cons h ih

private theorem PendingLinked.mark (h : PendingLinked labels seen ts us) (pc : Nat) :
    PendingLinked labels (seen.set! pc true) ts us := by
  induction h with
  | nil => exact .nil
  | cons ht _ ih => exact .cons ht ih
  | skip hi _ ih =>
    refine .skip (hi.imp_right ?_) ih
    rintro ⟨p, ht, hm⟩
    exact ⟨p, ht, hm.keep pc⟩

private theorem PendingLinked.prefix (h : PendingLinked labels seen ts us)
    (hs : ∀ u ∈ extra, Ignored labels seen (Thread.pc u)) :
    PendingLinked labels seen ts (extra ++ us) := by
  induction extra with
  | nil => exact h
  | cons u rest ih => exact .skip (hs u (by simp)) (ih (fun u hu => hs u (by simp [hu])))

private theorem Detour.destinations (h : Detour labels p (rank + 1) i) :
    ∃ a b, i = .split a b ∧ InRoute labels p a ∧ InRoute labels p b ∧
      (Closer labels p (rank + 1) a ∨ Closer labels p (rank + 1) b) := by
  cases i with
  | split a b => exact ⟨a, b, rfl, h⟩
  | _ => exact False.elim h

-- During transit, a pending route has smaller rank than every marked route to the same PC.
private def FreshRoute (labels : Array Label) (pc : Nat) (seen : Array Bool) (block : List Nat) : Prop :=
  ∃ q ∈ block, ∃ rank, labels[q]? = some (.dest pc rank) ∧
    ∀ ⦃x r⦄, labels[x]? = some (.dest pc r) → Marked seen x → rank < r

private theorem SeenLinked.fresh_route (hs : SeenLinked labels left right) (ht : To labels q p)
    (hn : ¬ Marked left p) : FreshRoute labels p right [q] := by
  obtain ⟨rank, hq⟩ := ht
  refine ⟨q, by simp, rank, hq, ?_⟩
  intro x r hx hm
  exact False.elim (hn ((hs hx).1 hm))

private theorem FreshRoute.skip (h : FreshRoute labels pc seen (q :: qs))
    (hs : Marked seen q ∨ labels[q]? = some .dead) : FreshRoute labels pc seen qs := by
  obtain ⟨x, hx, r, ht, hmin⟩ := h
  refine ⟨x, (List.mem_cons.mp hx).resolve_left ?_, r, ht, hmin⟩
  rintro rfl
  rcases hs with hm | hd
  · exact (Nat.lt_irrefl _) (hmin ht hm)
  · simp [hd] at ht

private theorem FreshRoute.dead (h : FreshRoute labels pc seen (q :: qs)) (hd : labels[q]? = some .dead) :
    FreshRoute labels pc (seen.set! q true) qs := by
  obtain ⟨x, hx, rank, ht, hmin⟩ := h.skip (.inr hd)
  refine ⟨x, hx, rank, ht, ?_⟩
  intro y r hy hh
  have he : q ≠ y := by rintro rfl; simp [hd] at hy
  exact hmin hy (by simpa only [Marked, at_set_ne he] using hh)

private theorem FreshRoute.split (h : FreshRoute labels pc seen (q :: qs))
    (hq : labels[q]? = some (.dest pc (rank + 1)))
    (hc : Closer labels pc (rank + 1) a ∨ Closer labels pc (rank + 1) b) :
    FreshRoute labels pc (seen.set! q true) (a :: b :: qs) := by
  obtain ⟨x, hx, k, ht, hmin⟩ := h
  have lower {k' : Nat} (hle : k' ≤ k) (hlo : k' < rank + 1) :
      ∀ ⦃y r⦄, labels[y]? = some (.dest pc r) → Marked (seen.set! q true) y → k' < r := by
    intro y r hy hm
    by_cases he : q = y
    · subst y
      exact (Label.dest.inj (Option.some.inj (hq.symm.trans hy))).2 ▸ hlo
    · exact Nat.lt_of_le_of_lt hle (hmin hy (by simpa only [Marked, at_set_ne he] using hm))
  by_cases hk : k < rank + 1
  · have htail : x ∈ qs := (List.mem_cons.mp hx).resolve_left (by rintro rfl; simp [hq] at ht; omega)
    exact ⟨x, by simp [htail], k, ht, lower (Nat.le_refl _) hk⟩
  · rcases hc with ⟨r, hl, ha⟩ | ⟨r, hl, hb⟩
    · exact ⟨a, by simp, r, ha, lower (by omega) hl⟩
    · exact ⟨b, by simp, r, hb, lower (by omega) hl⟩

private theorem empty_class (here : Cursor) :
    (Cursor.nextRune here).any (fun c => CharClass.contains c.val []) = false := by
  cases Cursor.nextRune here <;> rfl

-- Drain just the route block, stopping before its first live instruction. No other destination
-- or capture can be visited in the block. Each detour has a branch of strictly smaller rank.
private theorem reach_live {orig rew : Program} (h : Linked orig.code rew.code labels []) (here : Cursor) (t : Thread)
    (suffix revNext : List Thread) (m : Option Match) (next : List Thread)
    (fuel : Nat) (block : List Nat) (seen : Array Bool) (steps : Nat)
    (hb : ∀ pc ∈ block, InRoute labels (Thread.pc t) pc)
    (hf : FreshRoute labels (Thread.pc t) seen block)
    (hrun : PositionReport.result (advance rew here fuel (block.map (atPc t) ++ suffix) seen revNext steps) =
      .ok (m, next)) :
    ∃ (k q : Nat) (tail : List Nat) (seen' : Array Bool) (steps' : Nat),
      k < fuel ∧ labels[q]? = some (.dest (Thread.pc t) 0) ∧
      ¬ Marked seen' q ∧ (∀ pc ∈ tail, InRoute labels (Thread.pc t) pc) ∧ seen'.size = seen.size ∧
      SeenOutside labels (Thread.pc t) seen seen' ∧
      PositionReport.result (advance rew here (k+1) (atPc t q :: (tail.map (atPc t) ++ suffix)) seen' revNext steps') =
        .ok (m, next) := by
  induction fuel generalizing block seen steps with
  | zero =>
    cases block with
    | nil => obtain ⟨_, hm, _⟩ := hf; simp at hm
    | cons q qs => simp [advance.eq_2] at hrun
  | succ fuel ih =>
    cases block with
    | nil => obtain ⟨_, hm, _⟩ := hf; simp at hm
    | cons q qs =>
      have hq := hb q (by simp)
      have hqs : ∀ x ∈ qs, InRoute labels (Thread.pc t) x := fun x hx => hb x (by simp [hx])
      change PositionReport.result
        (advance rew here (fuel+1) (atPc t q :: (qs.map (atPc t) ++ suffix)) seen revNext steps) = _ at hrun
      by_cases hm : Marked seen q
      · simp only [advance.eq_3, atPc, beq_iff_eq, show seen[q]? = some true from hm, ite_true] at hrun
        obtain ⟨k, x, tail, seen', steps', hk, hx, hn, htail, hs, ho, hr⟩ :=
          ih qs seen (steps+1) hqs (hf.skip (.inl hm)) hrun
        exact ⟨k, x, tail, seen', steps', by omega, hx, hn, htail, hs, ho, hr⟩
      · rcases hq with ⟨rank, hd⟩ | hd
        · cases rank with
          | zero => exact ⟨fuel, q, qs, seen, steps, by omega, hd, hm, hqs, rfl, by intro x p r h hp; rfl, hrun⟩
          | succ rank =>
            obtain ⟨i, hi, hdet⟩ := h.pass hd (by simp)
            obtain ⟨a, b, rfl, ha, hb, hc⟩ := hdet.destinations
            simp only [advance.eq_3, atPc, beq_iff_eq, ite_eq_right (show seen[q]? ≠ some true from hm), hi] at hrun
            have hprefix : ∀ x ∈ a :: b :: qs, InRoute labels (Thread.pc t) x := by
              intro x hx
              simp only [List.mem_cons] at hx
              rcases hx with rfl | rfl | hx
              · exact ha
              · exact hb
              · exact hqs x hx
            obtain ⟨k, x, tail, seen', steps', hk, hx, hn, htail, hs, ho, hr⟩ :=
              ih (a :: b :: qs) (seen.set! q true) (steps+1) hprefix (hf.split hd hc) hrun
            exact ⟨k, x, tail, seen', steps', by omega, hx, hn, htail, by simpa using hs,
              by intro x p r hl hp; exact (ho hl hp).trans (SeenOutside.mark (.inl ⟨_, hd⟩) hl hp), hr⟩
        · obtain ⟨k, hi⟩ := h.dead hd
          simp only [advance.eq_3, atPc, beq_iff_eq, ite_eq_right (show seen[q]? ≠ some true from hm), hi,
            empty_class, Bool.false_eq_true, ite_false] at hrun
          obtain ⟨k', x, tail, seen', steps', hk, hx, hn, htail, hs, ho, hr⟩ :=
            ih qs (seen.set! q true) (steps+1) hqs (hf.dead hd) hrun
          exact ⟨k', x, tail, seen', steps', by omega, hx, hn, htail, by simpa using hs,
            by intro x p r hl hp; exact (ho hl hp).trans (SeenOutside.mark (.inr hd) hl hp), hr⟩

private theorem advance_ignored {orig rew : Program} (h : Linked orig.code rew.code labels [])
    (here : Cursor) (fuel : Nat) (t : Thread) (tail revNext : List Thread) (steps : Nat)
    (hs : SeenLinked labels left right) (ht : Ignored labels left (Thread.pc t)) :
    ∃ (extra : List Thread) (right' : Array Bool), SeenLinked labels left right' ∧ right'.size = right.size ∧
      (∀ u ∈ extra, Ignored labels left (Thread.pc u)) ∧
      PositionReport.result (advance rew here (fuel+1) (t :: tail) right revNext steps) =
        PositionReport.result (advance rew here fuel (extra ++ tail) right' revNext (steps+1)) := by
  by_cases hm : Marked right (Thread.pc t)
  · refine ⟨[], right, hs, rfl, by simp, ?_⟩
    simp only [advance.eq_3, beq_iff_eq, ite_eq_left (show right[Thread.pc t]? = some true from hm),
      List.nil_append]
  · have hs' := hs.mark_ignored ht
    rcases ht with hd | ⟨p, ⟨rank, hp⟩, hseen⟩
    · obtain ⟨_, hi⟩ := h.dead hd
      refine ⟨[], right.set! (Thread.pc t) true, hs', by simp, by simp, ?_⟩
      simp only [advance.eq_3, beq_iff_eq, ite_eq_right (show right[Thread.pc t]? ≠ some true from hm),
        hi, empty_class, Bool.false_eq_true, ite_false, List.nil_append]
    · cases rank with
      | zero => exact False.elim (hm ((hs hp).2 rfl hseen))
      | succ rank =>
        obtain ⟨i, hi, hd⟩ := h.pass hp (by simp)
        obtain ⟨a, b, rfl, ha, hb, _⟩ := hd.destinations
        refine ⟨[atPc t a, atPc t b], right.set! (Thread.pc t) true, hs', by simp, ?_, ?_⟩
        · intro u hu
          simp only [List.mem_cons, List.not_mem_nil, or_false] at hu
          rcases hu with rfl | rfl
          · exact ha.ignored hseen
          · exact hb.ignored hseen
        · simp only [advance.eq_3, atPc, beq_iff_eq, ite_eq_right (show right[Thread.pc t]? ≠ some true from hm), hi,
            List.cons_append, List.nil_append]

-- Compare successful runs independently of their budgets and step counters. At a live
-- instruction both runs update the same capture data or queue the same ordered choices.
private theorem advance_linked {orig rew : Program} (h : Linked orig.code rew.code labels []) (here : Cursor)
    (fuelL fuelR : Nat) (ts us revL revR : List Thread) (left right : Array Bool) (stepsL stepsR : Nat)
    (hsL : left.size = orig.size) (hsR : right.size = rew.size) (hs : SeenLinked labels left right)
    (hp : PendingLinked labels left ts us) (ho : ThreadsLinked labels revL revR)
    (hL : PositionReport.result (advance orig here fuelL ts left revL stepsL) = .ok (matchL, nextL))
    (hR : PositionReport.result (advance rew here fuelR us right revR stepsR) = .ok (matchR, nextR)) :
    matchL = matchR ∧ ThreadsLinked labels nextL nextR := by
  induction fuelR using Nat.strongRecOn generalizing fuelL ts us revL revR left right stepsL stepsR with
  | ind fuelR ih =>
    cases hp with
    | nil =>
      rw [advance.eq_1] at hL hR
      cases hL
      cases hR
      exact ⟨rfl, ho.reverse⟩
    | @skip u ts us hskip hp =>
      cases fuelR with
      | zero => simp [advance.eq_2] at hR
      | succ fuelR =>
        obtain ⟨extra, right', hs', hsize, hextra, hstep⟩ := advance_ignored h here fuelR u us revR stepsR hs hskip
        exact ih fuelR (Nat.lt_succ_self _) fuelL ts (extra ++ us) revL revR left right' stepsL (stepsR+1)
          hsL (hsize.trans hsR) hs' (hp.prefix hextra) ho hL (hstep ▸ hR)
    | @cons t u ts us ht hp =>
      cases ht with
      | @mk q p start slots ht =>
        cases fuelL with
        | zero => simp [advance.eq_2] at hL
        | succ fuelL =>
          simp only [advance.eq_3, beq_iff_eq] at hL
          by_cases hm : Marked left p
          · simp only [ite_eq_left (show left[p]? = some true from hm)] at hL
            cases fuelR with
            | zero => simp [advance.eq_2] at hR
            | succ fuelR =>
              obtain ⟨extra, right', hs', hsize, hextra, hstep⟩ :=
                advance_ignored h here fuelR (Thread.mk q start slots) us revR stepsR hs (.inr ⟨p, ht, hm⟩)
              exact ih fuelR (Nat.lt_succ_self _) fuelL ts (extra ++ us) revL revR left right' (stepsL+1) (stepsR+1)
                hsL (hsize.trans hsR) hs' (hp.prefix hextra) ho hL (hstep ▸ hR)
          · have hroute : ∀ x ∈ [q], InRoute labels p x := by
              intro x hx
              obtain rfl := List.mem_singleton.mp hx
              exact .inl ht
            obtain ⟨k, v, tail, right', steps', hk, hv, hn, htail, hsize, houtside, hR⟩ :=
              reach_live h here (Thread.mk p start slots) us revR matchR nextR fuelR [q] right stepsR
                hroute (hs.fresh_route ht hm) hR
            obtain ⟨i, j, hi, hj, hinst⟩ := h.live hv
            simp only [ite_eq_right (show left[p]? ≠ some true from hm), hi] at hL
            simp only [advance.eq_3, atPc, beq_iff_eq, ite_eq_right (show right'[v]? ≠ some true from hn), hj] at hR
            let left' := left.set! p true
            let right'' := right'.set! v true
            have hs' : SeenLinked labels left' right'' := hs.consume h houtside hv hsL (hsize.trans hsR)
            have hskip : ∀ u ∈ tail.map (atPc (Thread.mk p start slots)), Ignored labels left' (Thread.pc u) := by
              intro u hu
              obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hu
              exact (htail x hx).ignored (at_set_eq (hsL ▸ h.bound hv))
            have pending' := (hp.mark p).prefix hskip
            have cont {pendingL pendingR outL outR : List Thread}
                (hp' : PendingLinked labels left' pendingL pendingR) (ho' : ThreadsLinked labels outL outR)
                (hl : PositionReport.result (advance orig here fuelL pendingL left' outL (stepsL+1)) = .ok (matchL, nextL))
                (hr : PositionReport.result (advance rew here k pendingR right'' outR (steps'+1)) = .ok (matchR, nextR)) :
                matchL = matchR ∧ ThreadsLinked labels nextL nextR :=
              ih k hk fuelL pendingL pendingR outL outR left' right'' (stepsL+1) (steps'+1)
                (by simpa [left'] using hsL) (by simpa [right''] using hsize.trans hsR) hs' hp' ho' hl hr
            cases hinst with
            | fail => exact cont pending' ho hL hR
            | accept =>
              cases hL
              cases hR
              exact ⟨rfl, ho.reverse⟩
            | split ha hb => exact cont (.cons (.mk start slots ha) (.cons (.mk start slots hb) pending')) ho hL hR
            | save ht => exact cont (.cons (.mk start _ ht) pending') ho hL hR
            | @emptyWidth q p kind ht =>
              cases ha : assertion kind here <;> simp only [ha, Bool.false_eq_true, ite_false, ite_true] at hL hR
              · exact cont pending' ho hL hR
              · exact cont (.cons (.mk start slots ht) pending') ho hL hR
            | @charClass q p rs ht =>
              cases hm : (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) <;>
                simp only [hm, Bool.false_eq_true, ite_false, ite_true] at hL hR
              · exact cont pending' ho hL hR
              · exact cont pending' (.cons (.mk start slots ht) ho) hL hR

private theorem not_marked_clear (n pc : Nat) : ¬ Marked (Array.replicate n false) pc := by
  simp [Marked, Array.getElem?_replicate]

private theorem clear_seen_linked (labels : Array Label) (n m : Nat) :
    SeenLinked labels (Array.replicate n false) (Array.replicate m false) := by
  intro q p r _
  exact ⟨fun h => (not_marked_clear _ _ h).elim, fun _ h => (not_marked_clear _ _ h).elim⟩

-- The nullable-loop example witnesses the simulation invariants at its first boundary.
private theorem linked_loop_initial_state :
    let r := Regexp.star (.rep (.capture 1 "z" .empty) 0 (some 0) false) false
    let orig := compile r
    let rew := compile r.rewriteZeroCounts
    let here := Input.cursor (decodeInput "") 0
    let seed (p : Program) := Thread.mk p.entry (Cursor.byteIndex here)
      (Array.replicate (2 * p.subexpNames.size) (-1))
    let left := Array.replicate orig.size false
    let right := Array.replicate rew.size false
    ∃ labels, Linked orig.code rew.code labels [] ∧ SeenLinked labels left right ∧
      ThreadsLinked labels [seed orig] [seed rew] ∧ PendingLinked labels left [seed orig] [seed rew] ∧
      FreshRoute labels orig.entry right [rew.entry] ∧ SeenOutside labels orig.entry right right := by
  intro r orig rew here seed left right
  obtain ⟨_, _, labels, h, ht⟩ := linked_loop_inventory
  have hs := clear_seen_linked labels orig.size rew.size
  have hp : ThreadsLinked labels [seed orig] [seed rew] := by
    dsimp only [seed]
    rw [show orig.subexpNames = rew.subexpNames from (compile_rewrite_metadata r).1]
    exact .cons (.mk _ _ ht) .nil
  exact ⟨labels, h, hs, hp, hp.pending left, hs.fresh_route ht (not_marked_clear _ _), by intro x p r h hp; rfl⟩

private theorem advance_at_boundary {p : Program} {frames : Frames} (hc : CodeFits p.code frames)
    (here : Cursor) (seeds : List Thread) (steps : Nat)
    (hl : seeds.length ≤ p.size + 1) (hv : ValidPcs p seeds) :
    ∃ m next, PositionReport.result (advance p here (positionBudget p) seeds (Array.replicate p.size false) [] steps) =
      .ok (m, next) ∧ next.length ≤ p.size := by
  have hf : fresh (Array.replicate p.size false) = p.size := by simp [fresh, Array.countP_replicate]
  obtain ⟨m, next, hr, _, hn, _⟩ := advance_bounded p frames hc here (positionBudget p)
    seeds (Array.replicate p.size false) [] steps (by simp)
    (by rw [hf]; unfold positionBudget; omega) hv (by simp [hf]) (by simp [ValidPcs])
  exact ⟨m, next, hr, hn⟩

private theorem search_linked {orig rew : Program} {framesL framesR : Frames}
    (h : Linked orig.code rew.code labels []) (he : To labels rew.entry orig.entry)
    (hcL : CodeFits orig.code framesL) (hcR : CodeFits rew.code framesR)
    (input : Input) (blank : Array Int) (positions pos : Nat)
    (ts us : List Thread) (best : Option Match) (stepsL stepsR : Nat)
    (hp : ThreadsLinked labels ts us) (hlL : ts.length ≤ orig.size) (hlR : us.length ≤ rew.size) :
    (search orig input blank positions pos ts best stepsL).result =
      (search rew input blank positions pos us best stepsR).result := by
  induction positions generalizing pos ts us best stepsL stepsR with
  | zero => simp only [search.eq_1]
  | succ positions ih =>
    have hempty : ts.isEmpty = us.isEmpty := by cases hp <;> rfl
    simp only [search.eq_2, hempty]
    split
    · rfl
    · let here := Input.cursor input pos
      let entry (p : Program) := Thread.mk p.entry (Cursor.byteIndex here) blank
      let seeded (p : Program) (seeds : List Thread) := if best.isSome then seeds else seeds ++ [entry p]
      have seed_length (p : Program) (seeds : List Thread) (hl : seeds.length ≤ p.size) :
          (seeded p seeds).length ≤ p.size + 1 := by
        cases best with
        | none => simpa [seeded] using Nat.succ_le_succ hl
        | some _ => exact Nat.le_succ_of_le hl
      have hseeds : ThreadsLinked labels (seeded orig ts) (seeded rew us) := by
        cases best with
        | none => exact hp.append (.cons (.mk _ _ he) .nil)
        | some _ => exact hp
      obtain ⟨validL, validR⟩ := hseeds.valid h
      obtain ⟨mL, nextL, hL, hnL⟩ := advance_at_boundary hcL here (seeded orig ts) stepsL
        (seed_length orig ts hlL) validL
      obtain ⟨mR, nextR, hR, hnR⟩ := advance_at_boundary hcR here (seeded rew us) stepsR
        (seed_length rew us hlR) validR
      obtain ⟨rfl, hnext⟩ := advance_linked h here (positionBudget orig) (positionBudget rew)
        (seeded orig ts) (seeded rew us) [] [] (Array.replicate orig.size false) (Array.replicate rew.size false)
        stepsL stepsR (by simp) (by simp) (clear_seen_linked labels _ _) (hseeds.pending _) .nil hL hR
      rw [hL, hR]
      exact ih (pos+1) nextL nextR (mL.or best) _ _ hnext hnL hnR

/-- Rewriting exact-zero repeats anywhere preserves compiled metadata and search results. -/
theorem zero_count_rewrite_sound (r : Regexp) (input : String) (start : Nat) :
    let orig := compile r
    let rewritten := compile r.rewriteZeroCounts
    orig.subexpNames = rewritten.subexpNames ∧ orig.numSubexp = rewritten.numSubexp ∧
      (pikeSearch orig input start).result = (pikeSearch rewritten input start).result := by
  obtain ⟨hn, hc⟩ := compile_rewrite_metadata r
  refine ⟨hn, hc, ?_⟩
  obtain ⟨labels, h, he⟩ := compile_linked r
  obtain ⟨_, hcl, _⟩ := compiled_code_fits r
  obtain ⟨_, hcr, _⟩ := compiled_code_fits r.rewriteZeroCounts
  unfold pikeSearch searchFrom
  rw [hn]
  exact search_linked h he hcl hcr (decodeInput input) _ _ start [] [] none 0 0 .nil (by simp) (by simp)

#print axioms compile_linked
#print axioms compile_rewrite_metadata
#print axioms zero_count_rewrite_sound

end GoRegexSpec.Proofs

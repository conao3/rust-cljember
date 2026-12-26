leanfran::lean! {
    pub mod generated;
    r#"
    def stepReach (edges : List (UInt64 × UInt64)) (acc : List UInt64) (u : UInt64) : Bool :=
      acc.contains u || edges.any (fun e => e.1 == u && acc.contains e.2)

    def expandOnce (nodes : List UInt64) (edges : List (UInt64 × UInt64)) (acc : List UInt64) :
        List UInt64 :=
      nodes.filter (stepReach edges acc)

    def iterateReach (fuel : Nat) (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) : List UInt64 :=
      match fuel with
      | 0 => acc
      | fuel' + 1 =>
        let next := expandOnce nodes edges acc
        if next == acc then acc else iterateReach fuel' nodes edges next

    def reverseClosure (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (changed : List UInt64) : List UInt64 :=
      let seeds := nodes.filter (fun u => changed.contains u)
      iterateReach nodes.length nodes edges seeds

    def affectedTests (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (testNodes : List UInt64) (changed : List UInt64) : List UInt64 :=
      (reverseClosure nodes edges changed).filter (fun u => testNodes.contains u)

    def isReady (remaining : List UInt64) (edges : List (UInt64 × UInt64)) (u : UInt64) : Bool :=
      !(edges.any (fun e => e.1 == u && remaining.contains e.2))

    def topoLoop (fuel : Nat) (remaining : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) : Option (List UInt64) :=
      match remaining with
      | [] => some acc
      | _ :: _ =>
        match fuel with
        | 0 => none
        | fuel' + 1 =>
          let ready := remaining.filter (isReady remaining edges)
          if ready.isEmpty then
            none
          else
            let nextRemaining := remaining.filter (fun u => !(ready.contains u))
            topoLoop fuel' nextRemaining edges (acc ++ ready)

    def topoSort (nodes : List UInt64) (edges : List (UInt64 × UInt64)) : Option (List UInt64) :=
      topoLoop nodes.length nodes edges []

    def orderRespectsEdges (order : List UInt64) (edges : List (UInt64 × UInt64)) : Bool :=
      edges.all (fun e =>
        if order.contains e.1 && order.contains e.2 then
          order.idxOf e.2 < order.idxOf e.1
        else
          true)

    private theorem mem_expandOnce_iff (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) (u : UInt64) :
        u ∈ expandOnce nodes edges acc ↔
          u ∈ nodes ∧ (u ∈ acc ∨ ∃ e ∈ edges, e.1 = u ∧ e.2 ∈ acc) := by
      simp [expandOnce, stepReach, List.mem_filter, List.any_eq_true]

    private theorem expandOnce_subset_nodes (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) :
        ∀ u ∈ expandOnce nodes edges acc, u ∈ nodes := by
      intro u hu
      exact ((mem_expandOnce_iff nodes edges acc u).mp hu).1

    private theorem expandOnce_mono_acc (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) (hsub : ∀ u ∈ acc, u ∈ nodes) :
        ∀ u ∈ acc, u ∈ expandOnce nodes edges acc := by
      intro u hu
      exact (mem_expandOnce_iff nodes edges acc u).mpr ⟨hsub u hu, Or.inl hu⟩

    private theorem expandOnce_mono_set (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        {a b : List UInt64} (h : ∀ u ∈ a, u ∈ b) :
        ∀ u ∈ expandOnce nodes edges a, u ∈ expandOnce nodes edges b := by
      intro u hu
      rcases (mem_expandOnce_iff nodes edges a u).mp hu with ⟨hun, hor⟩
      apply (mem_expandOnce_iff nodes edges b u).mpr
      refine ⟨hun, ?_⟩
      rcases hor with hua | ⟨e, he, he1, he2⟩
      · exact Or.inl (h u hua)
      · exact Or.inr ⟨e, he, he1, h e.2 he2⟩

    private theorem iterateReach_fixed (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc : List UInt64)
        (hfix : expandOnce nodes edges acc = acc) :
        iterateReach fuel nodes edges acc = acc := by
      cases fuel <;> simp [iterateReach, hfix]

    private theorem iterateReach_succ (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc : List UInt64) :
        iterateReach (fuel + 1) nodes edges acc =
          iterateReach fuel nodes edges (expandOnce nodes edges acc) := by
      by_cases hfix : expandOnce nodes edges acc = acc
      case pos => simp [iterateReach_fixed, hfix]
      case neg => simp [iterateReach, hfix]

    private theorem iterateReach_subset_nodes (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc : List UInt64)
        (hsub : ∀ u ∈ acc, u ∈ nodes) :
        ∀ u ∈ iterateReach fuel nodes edges acc, u ∈ nodes := by
      induction fuel generalizing acc with
      | zero => exact hsub
      | succ f ih =>
        rw [iterateReach_succ]
        exact ih (expandOnce nodes edges acc) (expandOnce_subset_nodes nodes edges acc)

    private theorem iterateReach_contains_acc (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc : List UInt64)
        (hsub : ∀ u ∈ acc, u ∈ nodes) :
        ∀ u ∈ acc, u ∈ iterateReach fuel nodes edges acc := by
      induction fuel generalizing acc with
      | zero => intro u hu; exact hu
      | succ f ih =>
        rw [iterateReach_succ]
        intro u hu
        have hu1 := expandOnce_mono_acc nodes edges acc hsub u hu
        exact ih (expandOnce nodes edges acc) (expandOnce_subset_nodes nodes edges acc) u hu1

    private theorem iterateReach_mono (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) {a b : List UInt64}
        (h : ∀ u ∈ a, u ∈ b) :
        ∀ u ∈ iterateReach fuel nodes edges a, u ∈ iterateReach fuel nodes edges b := by
      induction fuel generalizing a b with
      | zero => exact h
      | succ f ih =>
        rw [iterateReach_succ, iterateReach_succ]
        exact ih (expandOnce_mono_set nodes edges h)

    private theorem iterateReach_sound (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (P : UInt64 → Prop)
        (hclosed : ∀ e ∈ edges, e.1 ∈ nodes → P e.2 → P e.1)
        (acc : List UInt64) (hacc : ∀ u ∈ acc, P u) :
        ∀ u ∈ iterateReach fuel nodes edges acc, P u := by
      induction fuel generalizing acc with
      | zero => exact hacc
      | succ f ih =>
        rw [iterateReach_succ]
        apply ih
        intro u hu
        rcases (mem_expandOnce_iff nodes edges acc u).mp hu with ⟨hun, hor⟩
        rcases hor with hua | ⟨e, he, he1, he2⟩
        · exact hacc u hua
        · subst he1
          exact hclosed e he hun (hacc e.2 he2)

    private theorem filter_length_mono (xs : List UInt64) (p q : UInt64 → Bool)
        (himp : ∀ x ∈ xs, p x = true → q x = true) :
        (xs.filter p).length ≤ (xs.filter q).length := by
      induction xs with
      | nil => simp
      | cons hd tl ih =>
        have htl := ih (fun x hx => himp x (List.mem_cons_of_mem hd hx))
        have hhd := himp hd (List.mem_cons_self ..)
        cases hph : p hd <;> cases hqh : q hd <;> simp [List.filter, hph, hqh] at * <;> omega

    private theorem filter_length_lt (xs : List UInt64) (p q : UInt64 → Bool)
        (himp : ∀ x ∈ xs, p x = true → q x = true)
        (hstrict : ∃ x ∈ xs, q x = true ∧ p x = false) :
        (xs.filter p).length < (xs.filter q).length := by
      induction xs with
      | nil =>
        rcases hstrict with ⟨x, hx, _⟩
        simp at hx
      | cons hd tl ih =>
        have himp_tl : ∀ x ∈ tl, p x = true → q x = true :=
          fun x hx => himp x (List.mem_cons_of_mem hd hx)
        rcases hstrict with ⟨x, hx, hqx, hpx⟩
        rcases List.mem_cons.mp hx with rfl | hxtl
        · have hle := filter_length_mono tl p q himp_tl
          simp [List.filter, hpx, hqx]
          omega
        · have ihlt := ih himp_tl ⟨x, hxtl, hqx, hpx⟩
          have hhd := himp hd (List.mem_cons_self ..)
          cases hph : p hd <;> cases hqh : q hd <;> simp [List.filter, hph, hqh] at * <;> omega

    private theorem iterateReach_step_eq (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (acc : List UInt64) (hfix : ∀ u ∈ expandOnce nodes edges acc, u ∈ acc)
        (hsub : ∀ u ∈ acc, u ∈ nodes) :
        ∀ fuel u, u ∈ iterateReach fuel nodes edges acc ↔ u ∈ acc := by
      intro fuel
      induction fuel generalizing acc with
      | zero => intro u; rfl
      | succ f ih =>
        intro u
        rw [iterateReach_succ]
        have heq_set : ∀ x, x ∈ expandOnce nodes edges acc ↔ x ∈ acc := fun x =>
          ⟨hfix x, expandOnce_mono_acc nodes edges acc hsub x⟩
        have hfix' : ∀ x ∈ expandOnce nodes edges (expandOnce nodes edges acc),
            x ∈ expandOnce nodes edges acc := by
          intro x hx
          rcases (mem_expandOnce_iff nodes edges (expandOnce nodes edges acc) x).mp hx with ⟨hxn, hor⟩
          apply (mem_expandOnce_iff nodes edges acc x).mpr
          refine ⟨hxn, ?_⟩
          rcases hor with hx1 | ⟨e, he, he1, he2⟩
          · exact Or.inl ((heq_set x).mp hx1)
          · exact Or.inr ⟨e, he, he1, (heq_set e.2).mp he2⟩
        have hih := ih (expandOnce nodes edges acc) hfix' (expandOnce_subset_nodes nodes edges acc) u
        exact hih.trans (heq_set u)

    private theorem iterateReach_closed_aux (fuel : Nat) (nodes : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc : List UInt64)
        (hsub : ∀ u ∈ acc, u ∈ nodes)
        (hfuel : nodes.length ≤ (nodes.filter (fun u => acc.contains u)).length + fuel) :
        ∀ u ∈ expandOnce nodes edges (iterateReach fuel nodes edges acc),
          u ∈ iterateReach fuel nodes edges acc := by
      induction fuel generalizing acc with
      | zero =>
        intro u hu
        have hge : nodes.length ≤ (nodes.filter (fun x => acc.contains x)).length := by omega
        have hle := List.length_filter_le (fun x => acc.contains x) nodes
        have heq : (nodes.filter (fun x => acc.contains x)).length = nodes.length :=
          Nat.le_antisymm hle hge
        have hall : ∀ x ∈ nodes, acc.contains x = true :=
          List.length_filter_eq_length_iff.mp heq
        rcases (mem_expandOnce_iff nodes edges acc u).mp hu with ⟨hun, _⟩
        exact List.contains_iff_mem.mp (hall u hun)
      | succ f ih =>
        by_cases hgrow : ∃ x ∈ nodes, x ∈ expandOnce nodes edges acc ∧ x ∉ acc
        · rcases hgrow with ⟨x, hxnodes, hxexp, hxnot⟩
          have hlt : (nodes.filter (fun y => acc.contains y)).length <
              (nodes.filter (fun y => (expandOnce nodes edges acc).contains y)).length := by
            apply filter_length_lt nodes (fun y => acc.contains y)
              (fun y => (expandOnce nodes edges acc).contains y)
            · intro y _ hy
              exact List.contains_iff_mem.mpr
                (expandOnce_mono_acc nodes edges acc hsub y (List.contains_iff_mem.mp hy))
            · refine ⟨x, hxnodes, List.contains_iff_mem.mpr hxexp, ?_⟩
              cases hcx : acc.contains x
              · rfl
              · exact False.elim (hxnot (List.contains_iff_mem.mp hcx))
          rw [iterateReach_succ]
          exact ih (expandOnce nodes edges acc) (expandOnce_subset_nodes nodes edges acc) (by omega)
        · have hfix : ∀ u ∈ expandOnce nodes edges acc, u ∈ acc := by
            intro u hu
            by_cases hmem : u ∈ acc
            · exact hmem
            · exfalso
              exact hgrow ⟨u, expandOnce_subset_nodes nodes edges acc u hu, hu, hmem⟩
          intro u hu
          have heq := iterateReach_step_eq nodes edges acc hfix hsub (f + 1)
          rw [heq u]
          have hu' : u ∈ expandOnce nodes edges acc := by
            rcases (mem_expandOnce_iff nodes edges (iterateReach (f + 1) nodes edges acc) u).mp hu with ⟨hun, hor⟩
            apply (mem_expandOnce_iff nodes edges acc u).mpr
            refine ⟨hun, ?_⟩
            rcases hor with hua | ⟨e, he, he1, he2⟩
            · exact Or.inl ((heq u).mp hua)
            · exact Or.inr ⟨e, he, he1, (heq e.2).mp he2⟩
          exact hfix u hu'

    theorem reverseClosure_subset_nodes (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (changed : List UInt64) :
        ∀ u ∈ reverseClosure nodes edges changed, u ∈ nodes := by
      apply iterateReach_subset_nodes
      intro u hu
      exact (List.mem_filter.mp hu).1

    theorem reverseClosure_contains_changed (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (changed : List UInt64) :
        ∀ u ∈ nodes, u ∈ changed → u ∈ reverseClosure nodes edges changed := by
      intro u hun huc
      apply iterateReach_contains_acc
      · intro x hx; exact (List.mem_filter.mp hx).1
      · exact List.mem_filter.mpr ⟨hun, List.contains_iff_mem.mpr huc⟩

    theorem reverseClosure_closed_under_edges (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (changed : List UInt64) :
        ∀ e ∈ edges, e.1 ∈ nodes → e.2 ∈ reverseClosure nodes edges changed →
          e.1 ∈ reverseClosure nodes edges changed := by
      intro e he he1 he2
      have hsub : ∀ u ∈ nodes.filter (fun x => changed.contains x), u ∈ nodes :=
        fun u hu => (List.mem_filter.mp hu).1
      have hclosed := iterateReach_closed_aux nodes.length nodes edges
        (nodes.filter (fun x => changed.contains x)) hsub (by omega)
      apply hclosed
      exact (mem_expandOnce_iff nodes edges _ e.1).mpr ⟨he1, Or.inr ⟨e, he, rfl, he2⟩⟩

    theorem reverseClosure_sound (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (changed : List UInt64) (P : UInt64 → Prop)
        (hseed : ∀ u ∈ nodes, u ∈ changed → P u)
        (hclosed : ∀ e ∈ edges, e.1 ∈ nodes → P e.2 → P e.1) :
        ∀ u ∈ reverseClosure nodes edges changed, P u := by
      apply iterateReach_sound nodes.length nodes edges P hclosed
      intro u hu
      rcases List.mem_filter.mp hu with ⟨hun, huc⟩
      exact hseed u hun (List.contains_iff_mem.mp huc)

    theorem reverseClosure_monotone (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (c1 c2 : List UInt64) (h : ∀ u ∈ c1, u ∈ c2) :
        ∀ u ∈ reverseClosure nodes edges c1, u ∈ reverseClosure nodes edges c2 := by
      apply iterateReach_mono
      intro u hu
      rcases List.mem_filter.mp hu with ⟨hun, huc⟩
      exact List.mem_filter.mpr ⟨hun, List.contains_iff_mem.mpr (h u (List.contains_iff_mem.mp huc))⟩

    theorem reverseClosure_empty_changed (nodes : List UInt64) (edges : List (UInt64 × UInt64)) :
        reverseClosure nodes edges [] = [] := by
      have h : ∀ u ∈ reverseClosure nodes edges [], False := by
        apply reverseClosure_sound nodes edges [] (fun _ => False)
        · intro _ _ hmem; cases hmem
        · intro _ _ _ hf; exact hf
      cases hrc : reverseClosure nodes edges [] with
      | nil => rfl
      | cons hd _ => exact False.elim (h hd (by simp [hrc]))

    theorem affectedTests_mem_iff (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (testNodes : List UInt64) (changed : List UInt64) (u : UInt64) :
        u ∈ affectedTests nodes edges testNodes changed ↔
          u ∈ reverseClosure nodes edges changed ∧ u ∈ testNodes := by
      simp [affectedTests, List.mem_filter]

    private theorem topoLoop_mem_iff (fuel : Nat) (remaining : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc order : List UInt64)
        (h : topoLoop fuel remaining edges acc = some order) :
        ∀ u, u ∈ order ↔ u ∈ acc ∨ u ∈ remaining := by
      induction fuel generalizing remaining acc with
      | zero =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          intro u
          simp
        | cons hd tl =>
          simp [topoLoop] at h
      | succ f ih =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          intro u
          simp
        | cons hd tl =>
          simp only [topoLoop] at h
          split at h
          · simp at h
          · have hih := ih _ _ h
            intro u
            rw [hih u]
            simp only [List.mem_append, List.mem_filter, Bool.not_eq_true']
            by_cases hready : isReady (hd :: tl) edges u = true
            · simp [hready]
              intro h1 _ _
              exact Or.inr h1
            · simp [hready]

    private theorem filter_partition_length (xs : List UInt64) (p : UInt64 → Bool) :
        (xs.filter p).length + (xs.filter (fun x => !(p x))).length = xs.length := by
      induction xs with
      | nil => simp
      | cons a as ih =>
        cases hpa : p a <;> simp [List.filter, hpa] <;> omega

    private theorem topoLoop_length (fuel : Nat) (remaining : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc order : List UInt64)
        (h : topoLoop fuel remaining edges acc = some order) :
        order.length = acc.length + remaining.length := by
      induction fuel generalizing remaining acc with
      | zero =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          simp
        | cons hd tl =>
          simp [topoLoop] at h
      | succ f ih =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          simp
        | cons hd tl =>
          simp only [topoLoop] at h
          split at h
          · simp at h
          · have hih := ih _ _ h
            rw [hih, List.length_append]
            have hcongr2 :
                ((hd :: tl).filter (fun u => !(((hd :: tl).filter (isReady (hd :: tl) edges)).contains u))) =
                ((hd :: tl).filter (fun u => !(isReady (hd :: tl) edges u))) := by
              apply List.filter_congr
              intro u hu
              cases hir : isReady (hd :: tl) edges u <;> simp [List.mem_filter, hu, hir]
            rw [hcongr2]
            have hpart := filter_partition_length (hd :: tl) (isReady (hd :: tl) edges)
            omega

    theorem topoSort_mem_iff (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (order : List UInt64) (h : topoSort nodes edges = some order) :
        ∀ u, u ∈ order ↔ u ∈ nodes := by
      intro u
      have := topoLoop_mem_iff nodes.length nodes edges [] order h u
      simpa using this

    theorem topoSort_length (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (order : List UInt64) (h : topoSort nodes edges = some order) :
        order.length = nodes.length := by
      have := topoLoop_length nodes.length nodes edges [] order h
      simpa using this

    private theorem idxOf_append_left {α : Type} [BEq α] [LawfulBEq α]
        {xs ys : List α} {a : α} (ha : a ∈ xs) :
        (xs ++ ys).idxOf a = xs.idxOf a := by
      induction xs with
      | nil => simp at ha
      | cons hd tl ih =>
        simp only [List.cons_append, List.idxOf_cons]
        by_cases h : hd == a
        · simp [h]
        · have hatl : a ∈ tl := by
            rcases List.mem_cons.mp ha with rfl | ht
            · simp at h
            · exact ht
          simp [h, ih hatl]

    private theorem idxOf_append_right {α : Type} [BEq α] [LawfulBEq α]
        {xs ys : List α} {a : α} (ha : a ∉ xs) :
        (xs ++ ys).idxOf a = xs.length + ys.idxOf a := by
      induction xs with
      | nil => simp
      | cons hd tl ih =>
        have hne : (hd == a) = false := by
          cases h : hd == a
          · rfl
          · exfalso
            have := eq_of_beq h
            subst this
            exact ha (List.mem_cons_self ..)
        have hatl : a ∉ tl := fun ht => ha (List.mem_cons_of_mem hd ht)
        simp [List.cons_append, List.idxOf_cons, hne, ih hatl, Nat.succ_add]

    private theorem topoLoop_respects_edges (fuel : Nat) (remaining : List UInt64)
        (edges : List (UInt64 × UInt64)) (acc order : List UInt64)
        (hdisj : ∀ x, x ∈ acc → x ∉ remaining)
        (hacc : ∀ e ∈ edges, e.1 ∈ acc → e.2 ∈ remaining → False)
        (hacc_ord : ∀ e ∈ edges, e.1 ∈ acc → e.2 ∈ acc → acc.idxOf e.2 < acc.idxOf e.1)
        (h : topoLoop fuel remaining edges acc = some order) :
        ∀ e ∈ edges, e.1 ∈ order → e.2 ∈ order → order.idxOf e.2 < order.idxOf e.1 := by
      induction fuel generalizing remaining acc with
      | zero =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          exact hacc_ord
        | cons hd tl =>
          simp [topoLoop] at h
      | succ f ih =>
        cases remaining with
        | nil =>
          simp [topoLoop] at h
          subst h
          exact hacc_ord
        | cons hd tl =>
          simp only [topoLoop] at h
          split at h
          · simp at h
          · let rem := hd :: tl
            let ready := rem.filter (isReady rem edges)
            let nextRem := rem.filter (fun u => !(ready.contains u))
            apply ih nextRem (acc ++ ready)
            · intro x hx hxn
              rcases List.mem_append.mp hx with hxa | hxr
              · exact hdisj x hxa (List.mem_filter.mp hxn).1
              · have hnot := (List.mem_filter.mp hxn).2
                simp at hnot
                exact hnot hxr
            · intro e he he1 he2
              have he2rem : e.2 ∈ rem := (List.mem_filter.mp he2).1
              rcases List.mem_append.mp he1 with h1a | h1r
              · exact hacc e he h1a he2rem
              · have hir := (List.mem_filter.mp h1r).2
                simp [isReady] at hir
                exact hir e.1 e.2 he rfl he2rem
            · intro e he he1 he2
              rcases List.mem_append.mp he1 with h1a | h1r
              · rcases List.mem_append.mp he2 with h2a | h2r
                · rw [idxOf_append_left h1a, idxOf_append_left h2a]
                  exact hacc_ord e he h1a h2a
                · exfalso
                  exact hacc e he h1a (List.mem_filter.mp h2r).1
              · rcases List.mem_append.mp he2 with h2a | h2r
                · have h1nota : e.1 ∉ acc := fun h1a => hdisj e.1 h1a (List.mem_filter.mp h1r).1
                  rw [idxOf_append_left h2a, idxOf_append_right h1nota]
                  have hlt : acc.idxOf e.2 < acc.length := List.idxOf_lt_length_of_mem h2a
                  omega
                · exfalso
                  have hir := (List.mem_filter.mp h1r).2
                  simp [isReady] at hir
                  exact hir e.1 e.2 he rfl (List.mem_filter.mp h2r).1
            · exact h

    theorem topoSort_respects_edges (nodes : List UInt64) (edges : List (UInt64 × UInt64))
        (order : List UInt64) (h : topoSort nodes edges = some order) :
        orderRespectsEdges order edges = true := by
      simp only [orderRespectsEdges, List.all_eq_true]
      intro e he
      split
      · rename_i hboth
        simp only [Bool.and_eq_true, List.contains_iff_mem] at hboth
        have hord := topoLoop_respects_edges nodes.length nodes edges [] order
          (by intro x hx; simp at hx)
          (by intro _ _ h1; simp at h1)
          (by intro _ _ h1; simp at h1)
          h
        exact decide_eq_true (hord e he hboth.1 hboth.2)
      · rfl

    theorem topoSort_isSome_implies_valid (nodes : List UInt64) (edges : List (UInt64 × UInt64)) :
        match topoSort nodes edges with
        | none => True
        | some order =>
          order.length = nodes.length ∧
          (nodes.all (fun u => order.contains u)) = true ∧
          (order.all (fun u => nodes.contains u)) = true ∧
          orderRespectsEdges order edges = true := by
      cases h : topoSort nodes edges with
      | none => trivial
      | some order =>
        refine ⟨topoSort_length nodes edges order h, ?_, ?_, topoSort_respects_edges nodes edges order h⟩
        · simp only [List.all_eq_true, List.contains_iff_mem]
          intro u hu
          exact (topoSort_mem_iff nodes edges order h u).mpr hu
        · simp only [List.all_eq_true, List.contains_iff_mem]
          intro u hu
          exact (topoSort_mem_iff nodes edges order h u).mp hu

    theorem topoSort_self_loop_none (u : UInt64) (rest : List UInt64)
        (edges : List (UInt64 × UInt64)) (hloop : (u, u) ∈ edges) :
        topoSort (u :: rest) edges = none := by
      cases h : topoSort (u :: rest) edges with
      | none => rfl
      | some order =>
        exfalso
        have hu : u ∈ order := (topoSort_mem_iff (u :: rest) edges order h u).mpr (List.mem_cons_self ..)
        have hord := topoLoop_respects_edges (u :: rest).length (u :: rest) edges [] order
          (by intro x hx; simp at hx)
          (by intro _ _ h1; simp at h1)
          (by intro _ _ h1; simp at h1)
          h
        have hlt := hord (u, u) hloop hu hu
        simp at hlt

    theorem topoSort_nil (edges : List (UInt64 × UInt64)) :
        topoSort [] edges = some [] := by
      rfl

    theorem topoSort_singleton_no_loop (u : UInt64) :
        topoSort [u] [] = some [u] := by
      simp [topoSort, topoLoop, isReady]

    theorem topoSort_pair_order (u v : UInt64) (hne : u ≠ v) :
        topoSort [u, v] [(u, v)] = some [v, u] := by
      simp [topoSort, topoLoop, isReady, hne, Ne.symm hne]
    "#
}

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadPlan {
    pub reload_order: Vec<String>,
    pub affected_tests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    CycleDetected { namespaces: Vec<String> },
}

pub fn plan_reload(
    all_namespaces: &BTreeSet<String>,
    deps: &BTreeMap<String, BTreeSet<String>>,
    test_namespaces: &BTreeSet<String>,
    changed_namespaces: &BTreeSet<String>,
) -> Result<ReloadPlan, PlanError> {
    let id_to_ns: Vec<String> = all_namespaces.iter().cloned().collect();
    let ns_to_id: BTreeMap<String, u64> = id_to_ns
        .iter()
        .enumerate()
        .map(|(idx, ns)| (ns.clone(), idx as u64))
        .collect();

    let nodes: Vec<u64> = (0..id_to_ns.len() as u64).collect();
    let mut edges: Vec<(u64, u64)> = Vec::new();
    for (caller, reqs) in deps {
        if let Some(&caller_id) = ns_to_id.get(caller) {
            for dep in reqs {
                if let Some(&dep_id) = ns_to_id.get(dep) {
                    edges.push((caller_id, dep_id));
                }
            }
        }
    }

    let test_ids: Vec<u64> = test_namespaces
        .iter()
        .filter_map(|ns| ns_to_id.get(ns).copied())
        .collect();
    let changed_ids: Vec<u64> = changed_namespaces
        .iter()
        .filter_map(|ns| ns_to_id.get(ns).copied())
        .collect();

    let closure_ids = generated::reverse_closure(nodes.clone(), edges.clone(), changed_ids.clone());
    let affected_ids = generated::affected_tests(nodes, edges.clone(), test_ids, changed_ids);

    let Some(order_ids) = generated::topo_sort(closure_ids.clone(), edges) else {
        let mut cyc: Vec<String> = closure_ids
            .into_iter()
            .filter_map(|id| id_to_ns.get(id as usize).cloned())
            .collect();
        cyc.sort();
        return Err(PlanError::CycleDetected { namespaces: cyc });
    };

    let reload_order: Vec<String> = order_ids
        .into_iter()
        .filter_map(|id| id_to_ns.get(id as usize).cloned())
        .collect();
    let affected_tests: Vec<String> = affected_ids
        .into_iter()
        .filter_map(|id| id_to_ns.get(id as usize).cloned())
        .collect();

    Ok(ReloadPlan {
        reload_order,
        affected_tests,
    })
}

/// Sort `subset` (restricted to `all_namespaces`) in topological dependency order
/// (dependencies before dependents), using the Lean-verified `topo_sort`.
pub fn topo_sort_subset(
    all_namespaces: &BTreeSet<String>,
    deps: &BTreeMap<String, BTreeSet<String>>,
    subset: &BTreeSet<String>,
) -> Result<Vec<String>, PlanError> {
    let id_to_ns: Vec<String> = subset
        .iter()
        .filter(|ns| all_namespaces.contains(*ns))
        .cloned()
        .collect();
    let ns_to_id: BTreeMap<String, u64> = id_to_ns
        .iter()
        .enumerate()
        .map(|(idx, ns)| (ns.clone(), idx as u64))
        .collect();

    let nodes: Vec<u64> = (0..id_to_ns.len() as u64).collect();
    let mut edges: Vec<(u64, u64)> = Vec::new();
    for (caller, reqs) in deps {
        if let Some(&caller_id) = ns_to_id.get(caller) {
            for dep in reqs {
                if let Some(&dep_id) = ns_to_id.get(dep) {
                    edges.push((caller_id, dep_id));
                }
            }
        }
    }

    let Some(order_ids) = generated::topo_sort(nodes, edges) else {
        return Err(PlanError::CycleDetected {
            namespaces: id_to_ns,
        });
    };

    Ok(order_ids
        .into_iter()
        .filter_map(|id| id_to_ns.get(id as usize).cloned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::generated::{expand_once, reverse_closure};

    /// The early exit must return exactly what running every round returns.
    #[test]
    fn reverse_closure_matches_exhaustive_iteration() {
        let mut state = 1u64;
        let mut next = |n: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 33) % n
        };
        for _ in 0..500 {
            let n = next(12);
            let nodes: Vec<u64> = (0..n).collect();
            // IDs up to `n + 1` include unknown nodes; edges may form cycles and self loops.
            let edges: Vec<_> = (0..next(20)).map(|_| (next(n + 2), next(n + 2))).collect();
            let changed: Vec<u64> = (0..next(4)).map(|_| next(n + 2)).collect();
            let mut full: Vec<u64> = nodes
                .iter()
                .copied()
                .filter(|u| changed.contains(u))
                .collect();
            for _ in 0..n {
                full = expand_once(nodes.clone(), edges.clone(), full);
            }
            assert_eq!(reverse_closure(nodes, edges, changed), full);
        }
    }
}

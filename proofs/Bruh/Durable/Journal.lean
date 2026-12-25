/-
# The journal file: torn tails and atomic batches

Bruh's journal is an append-only file of newline-terminated JSON lines. One
`append_records` call writes one line (a single record, or a `batch` envelope
holding several) with one `write_all`, then `fdatasync`s. A crash can therefore
leave at most the *last* line incomplete. Reopening scans the file, keeps every
complete record and cuts an incomplete final one off.

This module models that scan at the level of bytes and proves that reopening a
journal after a crash yields exactly the batches that were committed, each
whole or not at all.

Code modelled (paths relative to the repository root):

* `crates/session-store/src/journal.rs:251-265`  `Journal::append` (one line, one write)
* `crates/session-store/src/file_writer.rs:134-145` `FileWriter::record` (append, then sync)
* `crates/session-store/src/journal.rs:389-497`  `scan` / `scan_with`
* `crates/session-store/src/journal.rs:231-249`  `Journal::reopen` (truncate, terminate)
* `crates/session-store/src/journal.rs:160-191`  `Record::flatten` (batches to logical records)
-/

namespace Bruh.Durable.Journal

/-- What decoding one line says.
Models `decode::record` (`crates/session-store/src/journal/decode.rs:27-32`) as
classified by the scan (`crates/session-store/src/journal.rs:419-427`):
a record, a syntactically incomplete value (`serde_json::Error::is_eof`), or
anything else. -/
inductive Decoded (ρ : Type) where
  | ok (r : ρ)
  | eof
  | bad

/-- The line codec, with the three facts about it the proofs rely on.

* `enc_no_nl`: an encoded record contains no newline. serde_json's compact
  writer escapes control characters inside strings and emits no whitespace
  (`serde_json::to_vec`, used at `crates/session-store/src/journal.rs:258`).
* `dec_enc`: a record decodes to itself (round trip of `Record`).
* `dec_torn`: a proper, non-empty prefix of an encoded record is reported as
  *incomplete* (`is_eof`), never as a record and never as malformed. The encoding
  is one JSON object, so a proper prefix leaves a string, a literal or the
  object itself unclosed.

These are assumptions about `serde_json` and the derived decoders; they are
checked against the real codec by the reproduction in the report (every prefix
of real journal lines). -/
structure Codec (α ρ : Type) where
  nl : α
  enc : ρ → List α
  dec : List α → Decoded ρ
  enc_no_nl : ∀ r, nl ∉ enc r
  dec_enc : ∀ r, dec (enc r) = .ok r
  dec_torn : ∀ r p t, p ++ t = enc r → p ≠ [] → t ≠ [] → dec p = .eof

/-- The running result of a scan.
Models `Scan` (`crates/session-store/src/journal.rs:318-322`) together with the records visited:
`valid` is the file up to `valid_end`, `terminated` whether the last valid
record ended in a newline. -/
structure Scan (α ρ : Type) where
  recs : List ρ
  valid : List α
  terminated : Bool

variable {α ρ : Type}

/-- Scan the remaining bytes; `cur` is the line read so far.

Models the loop of `scan_with`/`decode_share` (`crates/session-store/src/journal.rs:415-433`, `journal.rs:535-556`):

* a line that ends in a newline must decode, or the scan fails
  (`crates/session-store/src/journal.rs:423-427`: "invalid journal record");
* a final line with no newline that decodes is a record, and is remembered as
  unterminated (`crates/session-store/src/journal.rs:420`, `journal.rs:429-430`);
* a final line with no newline that is incomplete ends the scan: it is the torn
  tail (`crates/session-store/src/journal.rs:422`);
* a final line with no newline that is malformed fails the scan.

The parallel decoding of shares is not modelled: it visits lines in file order
and stops at the first failure (`crates/session-store/src/journal.rs:388`, `journal.rs:393-395`). -/
def scanAux [DecidableEq α] (c : Codec α ρ) : List α → List α → Scan α ρ → Option (Scan α ρ)
  | [], [], s => some s
  | [], cur@(_ :: _), s =>
    match c.dec cur with
    | .ok r => some ⟨s.recs ++ [r], s.valid ++ cur, false⟩
    | .eof => some s
    | .bad => none
  | b :: bs, cur, s =>
    if b = c.nl then
      match c.dec cur with
      | .ok r => scanAux c bs [] ⟨s.recs ++ [r], s.valid ++ cur ++ [c.nl], true⟩
      | _ => none
    else scanAux c bs (cur ++ [b]) s

/-- Scan a journal body. The header line is taken as read and terminated
(`header_line`, `crates/session-store/src/journal.rs:292-312`; an unterminated but complete header is
terminated by `reopen` exactly as an unterminated record is). -/
def scan [DecidableEq α] (c : Codec α ρ) (file : List α) : Option (Scan α ρ) :=
  scanAux c file [] ⟨[], [], true⟩

/-- What a finished scan leaves on disk and replays.
Models the tail of `Journal::reopen` (`crates/session-store/src/journal.rs:235-241`): the file is cut at
`valid_end` and a missing final newline is written. -/
def finish (c : Codec α ρ) (s : Scan α ρ) : List α × List ρ :=
  (if s.terminated then s.valid else s.valid ++ [c.nl], s.recs)

/-- What reopening leaves on disk, and the records it replays.
Models `Journal::reopen` (`crates/session-store/src/journal.rs:231-249`). `none` is the refusal to open
(a malformed complete record: "an error before any file modification"). -/
def reopen [DecidableEq α] (c : Codec α ρ) (file : List α) : Option (List α × List ρ) :=
  (scan c file).map (finish c)

/-- The bytes of a sequence of committed lines.
Models repeated `Journal::append` (`crates/session-store/src/journal.rs:258-262`): each record's JSON
followed by one newline. -/
def lines (c : Codec α ρ) : List ρ → List α
  | [] => []
  | r :: rs => c.enc r ++ [c.nl] ++ lines c rs

theorem lines_append (c : Codec α ρ) (rs ss : List ρ) :
    lines c (rs ++ ss) = lines c rs ++ lines c ss := by
  induction rs with
  | nil => simp [lines]
  | cons r rs ih => simp [lines, ih]

/-! ## List helpers (kept local: no library beyond core) -/

private theorem snoc_cases {β : Type} (l : List β) : l = [] ∨ ∃ l' x, l = l' ++ [x] := by
  induction l with
  | nil => exact Or.inl rfl
  | cons a l ih =>
    right
    cases ih with
    | inl h => exact ⟨[], a, by simp [h]⟩
    | inr h =>
      obtain ⟨l', x, h⟩ := h
      exact ⟨a :: l', x, by simp [h]⟩

/-- A prefix of `a ++ [x]` is the whole of it or a prefix of `a`. -/
private theorem prefix_snoc {β : Type} (p t a : List β) (x : β) (h : p ++ t = a ++ [x]) :
    (t = [] ∧ p = a ++ [x]) ∨ ∃ t', t = t' ++ [x] ∧ p ++ t' = a := by
  cases snoc_cases t with
  | inl ht => left; subst ht; simpa using h
  | inr ht =>
    obtain ⟨t', y, ht⟩ := ht
    right
    subst ht
    rw [← List.append_assoc] at h
    have := List.append_inj' h rfl
    obtain ⟨h1, h2⟩ := this
    simp at h2
    subst h2
    exact ⟨t', rfl, h1⟩

/-- A prefix of `a ++ b` is a prefix of `a`, or `a` followed by a prefix of `b`. -/
private theorem prefix_append {β : Type} (q t a b : List β) (h : q ++ t = a ++ b) :
    (∃ t1, q ++ t1 = a) ∨ ∃ q', q = a ++ q' ∧ q' ++ t = b := by
  induction a generalizing q with
  | nil => right; exact ⟨q, by simp, by simpa using h⟩
  | cons x a ih =>
    cases q with
    | nil => left; exact ⟨x :: a, by simp⟩
    | cons y q0 =>
      simp only [List.cons_append, List.cons.injEq] at h
      obtain ⟨hy, h⟩ := h
      subst hy
      cases ih q0 h with
      | inl h1 =>
        obtain ⟨t1, h1⟩ := h1
        left; exact ⟨t1, by simp [h1]⟩
      | inr h2 =>
        obtain ⟨q', h2, h3⟩ := h2
        right; exact ⟨q', by simp [h2], h3⟩

/-! ## The scan of committed and torn lines -/

variable [DecidableEq α]

/-- Bytes without a newline only extend the current line. -/
theorem scanAux_no_nl (c : Codec α ρ) (l rest cur : List α) (s : Scan α ρ)
    (h : c.nl ∉ l) : scanAux c (l ++ rest) cur s = scanAux c rest (cur ++ l) s := by
  induction l generalizing cur with
  | nil => simp
  | cons b l ih =>
    have hb : b ≠ c.nl := by
      intro e; apply h; simp [e]
    have hl : c.nl ∉ l := by
      intro e; apply h; simp [e]
    simp only [List.cons_append, scanAux, hb, ↓reduceIte]
    rw [ih _ hl]
    simp

/-- One committed line is one record. -/
theorem scanAux_line (c : Codec α ρ) (r : ρ) (rest : List α) (s : Scan α ρ) :
    scanAux c (c.enc r ++ [c.nl] ++ rest) [] s
      = scanAux c rest [] ⟨s.recs ++ [r], s.valid ++ c.enc r ++ [c.nl], true⟩ := by
  rw [List.append_assoc, scanAux_no_nl c _ _ _ _ (c.enc_no_nl r)]
  simp [scanAux, c.dec_enc]

/-- A torn line (a proper prefix of an encoded record) is not a record. -/
theorem scanAux_torn (c : Codec α ρ) (r : ρ) (p t : List α) (s : Scan α ρ)
    (hp : p ++ t = c.enc r) (ht : t ≠ []) : scanAux c p [] s = some s := by
  have hnl : c.nl ∉ p := by
    intro e
    have := c.enc_no_nl r
    rw [← hp] at this
    exact this (List.mem_append_left _ e)
  have h2 := scanAux_no_nl c p [] [] s hnl
  simp only [List.append_nil, List.nil_append] at h2
  rw [h2]
  cases p with
  | nil => simp [scanAux]
  | cons b p' =>
    have hd := c.dec_torn r (b :: p') t hp (by simp) ht
    simp [scanAux, hd]

/-- A complete record without its newline is a record, remembered as
unterminated. -/
theorem scanAux_unterminated (c : Codec α ρ) (r : ρ) (s : Scan α ρ) (hne : c.enc r ≠ []) :
    scanAux c (c.enc r) [] s = some ⟨s.recs ++ [r], s.valid ++ c.enc r, false⟩ := by
  have h2 := scanAux_no_nl c (c.enc r) [] [] s (c.enc_no_nl r)
  simp only [List.append_nil, List.nil_append] at h2
  rw [h2]
  have hd := c.dec_enc r
  cases h : c.enc r with
  | nil => exact absurd h hne
  | cons b p' =>
    rw [h] at hd
    simp [scanAux, hd]

/-- Committed lines are replayed in order. -/
theorem scanAux_lines (c : Codec α ρ) (rs : List ρ) (rest : List α) (s : Scan α ρ)
    (hs : s.terminated = true) :
    scanAux c (lines c rs ++ rest) [] s
      = scanAux c rest [] ⟨s.recs ++ rs, s.valid ++ lines c rs, true⟩ := by
  induction rs generalizing s with
  | nil =>
    cases s with
    | mk recs valid terminated =>
      simp at hs
      simp [lines, hs]
  | cons r rs ih =>
    simp only [lines]
    rw [List.append_assoc, scanAux_line, ih _ rfl]
    simp [List.append_assoc]

/-- **A fully committed journal replays exactly its records** and is left as
it is: reopening is the identity on it. -/
theorem reopen_committed (c : Codec α ρ) (rs : List ρ) :
    reopen c (lines c rs) = some (lines c rs, rs) := by
  have h := scanAux_lines c rs [] ⟨[], [], true⟩ rfl
  simp at h
  simp [reopen, scan, h, scanAux, finish]

/-- The scan of any prefix of committed lines, from any terminated state:
some whole number of lines is kept. -/
theorem scanAux_prefix (c : Codec α ρ) (rs : List ρ) (q t : List α) (s : Scan α ρ)
    (hs : s.terminated = true) (h : q ++ t = lines c rs) :
    ∃ k, k ≤ rs.length ∧
      (scanAux c q [] s).map (finish c)
        = some (s.valid ++ lines c (rs.take k), s.recs ++ rs.take k) := by
  induction rs generalizing q s with
  | nil =>
    simp only [lines, List.append_eq_nil_iff] at h
    obtain ⟨hq, _⟩ := h
    subst hq
    exact ⟨0, Nat.le_refl _, by simp [scanAux, finish, hs, lines]⟩
  | cons r rs ih =>
    simp only [lines] at h
    cases prefix_append q t _ _ h with
    | inl h1 =>
      -- the cut is inside the first line
      obtain ⟨t1, h1⟩ := h1
      cases prefix_snoc q t1 (c.enc r) c.nl h1 with
      | inl hfull =>
        obtain ⟨_, hq⟩ := hfull
        subst hq
        refine ⟨1, by simp, ?_⟩
        have := scanAux_line c r [] s
        simp only [List.append_nil] at this
        rw [this]
        simp [scanAux, finish, lines]
      | inr hpre =>
        obtain ⟨t', _, hp⟩ := hpre
        cases snoc_cases t' with
        | inl ht' =>
          subst ht'
          simp only [List.append_nil] at hp
          subst hp
          by_cases hne : c.enc r = []
          · refine ⟨0, by simp, ?_⟩
            simp [hne, scanAux, finish, hs, lines]
          · refine ⟨1, by simp, ?_⟩
            rw [scanAux_unterminated c r s hne]
            simp [finish, lines]
        | inr ht' =>
          obtain ⟨t'', y, ht'⟩ := ht'
          have hne : t' ≠ [] := by rw [ht']; simp
          refine ⟨0, by simp, ?_⟩
          rw [scanAux_torn c r q t' s hp hne]
          simp [finish, hs, lines]
    | inr h2 =>
      -- the first line is whole; the cut is later
      obtain ⟨q', hq, h3⟩ := h2
      subst hq
      rw [scanAux_line]
      obtain ⟨k, hk, hres⟩ := ih q' ⟨s.recs ++ [r], s.valid ++ c.enc r ++ [c.nl], true⟩ rfl h3
      refine ⟨k + 1, by simp [hk], ?_⟩
      rw [hres]
      simp [lines, List.append_assoc]

/-- **Crash consistency of the journal file.** Whatever prefix `q` of the
committed byte stream survives, reopening succeeds and leaves exactly the
first `k` committed lines: every batch is there whole or not at all, in order,
and nothing after a missing batch is kept.

Guarantee abstraction: a crash leaves a prefix of the bytes that were
appended. With `fdatasync` after every append (`crates/session-store/src/file_writer.rs:141-142`) the
prefix ends inside the last line; the theorem does not need that. -/
theorem reopen_prefix (c : Codec α ρ) (rs : List ρ) (q t : List α)
    (h : q ++ t = lines c rs) :
    ∃ k, k ≤ rs.length ∧ reopen c q = some (lines c (rs.take k), rs.take k) := by
  obtain ⟨k, hk, hres⟩ := scanAux_prefix c rs q t ⟨[], [], true⟩ rfl h
  exact ⟨k, hk, by simpa [reopen, scan] using hres⟩

/-- **Crash consistency of one append.** The journal held the committed records
`rs` when appending `r` was interrupted, leaving a prefix `p` of the new line.
Reopening then leaves either exactly the old journal or exactly the journal
with `r` appended. -/
theorem reopen_after_crash (c : Codec α ρ) (rs : List ρ) (r : ρ) (p t : List α)
    (h : p ++ t = c.enc r ++ [c.nl]) :
    reopen c (lines c rs ++ p) = some (lines c rs, rs) ∨
    reopen c (lines c rs ++ p) = some (lines c (rs ++ [r]), rs ++ [r]) := by
  -- the old journal is a prefix of what survived, so at least `rs` is kept
  have hold := scanAux_lines c rs p ⟨[], [], true⟩ rfl
  simp only [List.nil_append] at hold
  cases prefix_snoc p t (c.enc r) c.nl h with
  | inl hfull =>
    right
    obtain ⟨_, hp⟩ := hfull
    subst hp
    have : lines c rs ++ (c.enc r ++ [c.nl]) = lines c (rs ++ [r]) := by
      simp [lines_append, lines]
    rw [this]
    exact reopen_committed c _
  | inr hpre =>
    obtain ⟨t', _, hp⟩ := hpre
    cases snoc_cases t' with
    | inl ht' =>
      subst ht'
      simp only [List.append_nil] at hp
      subst hp
      by_cases hne : c.enc r = []
      · left
        simp [hne, reopen_committed]
      · right
        simp only [reopen, scan, hold, scanAux_unterminated c r _ hne]
        simp [finish, lines_append, lines]
    | inr ht' =>
      left
      obtain ⟨t'', y, ht'⟩ := ht'
      have hne : t' ≠ [] := by rw [ht']; simp
      simp only [reopen, scan, hold, scanAux_torn c r p t' _ hp hne]
      simp [finish]

/-- **Reopening is idempotent**: what a reopen leaves is reopened unchanged.
So a crash during recovery (after the truncation, before or after the newline)
is recovered the same way. -/
theorem reopen_idempotent (c : Codec α ρ) (rs : List ρ) (q t : List α)
    (h : q ++ t = lines c rs) (f : List α) (rs' : List ρ)
    (hre : reopen c q = some (f, rs')) : reopen c f = some (f, rs') := by
  obtain ⟨k, _, hres⟩ := reopen_prefix c rs q t h
  rw [hres] at hre
  simp only [Option.some.injEq, Prod.mk.injEq] at hre
  obtain ⟨hf, hr⟩ := hre
  subst hf; subst hr
  exact reopen_committed c _

/-! ## Batches

A line is one `append_records` group. The logical journal is the concatenation
of the groups (`Record::flatten`, `crates/session-store/src/journal.rs:160-191`; `Loaded.records`). -/

/-- The logical records of a list of committed batches. (`crates/session-store/src/journal.rs:160`). -/
def logical {φ : Type} (batches : List (List φ)) : List φ := batches.flatten

/-- **Batches are atomic.** After any crash the replayed logical journal is the
concatenation of the first `k` committed batches, for some `k`: no batch is
ever replayed in part. -/
theorem replay_whole_batches {φ : Type} (c : Codec α (List φ)) (batches : List (List φ))
    (q t : List α) (h : q ++ t = lines c batches) :
    ∃ k, k ≤ batches.length ∧
      (reopen c q).map (fun x => logical x.2) = some (logical (batches.take k)) := by
  obtain ⟨k, hk, hres⟩ := reopen_prefix c batches q t h
  exact ⟨k, hk, by simp [hres]⟩

end Bruh.Durable.Journal

import Bruh.Config.Basic

/-!
# The MCP reconciler: generations, fencing, connection ownership

Model of the drive loop of `crates/mcp/src/lib.rs:690-936` for one configured
server id (`reconcile` lib.rs:939-1070, `start_setup` lib.rs:1072-1101, `schedule_retry`
lib.rs:1103-1115, `retry_generation` lib.rs:1117-1144, `finish` lib.rs:1232-1414, `publish_catalog`
lib.rs:1417-1453, `unhealthy_generation` lib.rs:1484-1534). Server ids are independent in the
code except through tool-name collisions, which appear here as a rejected
publication.

Abstraction:

* A setup attempt (`Connector::connect` / `authorize` in the `setups` JoinSet) is
  an in-flight task tagged with the generation it was started for. It ends in
  `Ok(Connected)` or `Err`, whether or not it was asked to cancel.
* Every `Ok` yields a fresh connection, identified by a number. A connection is
  *fenced* once `Connection::revoke` ran (by the reconciler or by the connection
  itself: process exit, call failure, failed refresh) and has a *cleanup* once a
  `connection.close()` job was spawned into `cleanups`.
* `published` is the connection whose catalog the server's source currently
  holds in the registry; `none` is the empty set or a closed source. This is
  exact for a host with one registry per reconciler (plain, one-shot, an
  embedded terminal host). For the daemon's shared hub see `Mounts` below.
* Assumption `A-abort`: an `Unhealthy` report is only ever delivered by the
  entry's live health task. The one place that aborts a health task whose
  generation goes on (mcp/src/lib.rs:1498-1500) runs either after that task returned
  (it is the reporter) or while it awaits the publication acknowledgement
  (mcp/src/lib.rs:1336), where `AbortHandle::abort` cancels it without an output.
* Stale retry timers are *not* assumed away: an aborted timer that had already
  fired may still be joined, and is filtered by generation.
-/

namespace Bruh.Config.Mcp

open Bruh.Config (upd upd_same upd_other)

/-- `Running` (mcp/src/lib.rs:411-427), as far as ownership goes. -/
structure Entry where
  /-- `generation`. -/
  gen : Nat
  /-- `setup.is_some()`: a setup attempt for this entry is in flight. -/
  setup : Bool
  /-- `connection`. -/
  conn : Option Nat
  /-- `health.is_some()`: the health/catalog task of `conn` is alive. -/
  health : Bool
  /-- `retry.is_some()`: a retry timer for this entry is pending. -/
  retry : Bool

/-- One configured server id inside `drive` (`mcp/src/lib.rs:703-715`). -/
structure State where
  /-- `generations[id]` (mcp/src/lib.rs:705). -/
  gen : Nat
  /-- `running[id]` (mcp/src/lib.rs:704). -/
  running : Option Entry
  /-- `drive` has left its loop (mcp/src/lib.rs:742, 899). -/
  closing : Bool
  /-- Setup tasks in flight, per generation tag (`setups`, mcp/src/lib.rs:706). -/
  setups : Nat → Nat
  /-- Retry timers that can still be joined, per generation (`retries`, mcp/src/lib.rs:708). -/
  retries : Nat → Nat
  /-- Next unused connection number (model-only). -/
  nextConn : Nat
  /-- `Connection::revoke` has run for the connection (mcp/src/lib.rs:77, 137-140). -/
  fenced : Nat → Bool
  /-- A `connection.close()` job was spawned (`cleanups`, mcp/src/lib.rs:709). -/
  cleanup : Nat → Bool
  /-- The connection whose catalog the source publishes. -/
  published : Option Nat

/-- `schedule_retry` on the timers (mcp/src/lib.rs:1103-1115): nothing when one is pending. -/
def bump (retries : Nat → Nat) (e : Entry) : Nat → Nat :=
  if e.retry = true then retries else upd retries e.gen (retries e.gen + 1)

theorem bump_false {retries : Nat → Nat} {e : Entry} (h : e.retry = false) :
    bump retries e = upd retries e.gen (retries e.gen + 1) := by
  simp [bump, h]

/-- One iteration of the drive loop (`mcp/src/lib.rs:740-897`), or a step of a
connection. -/
inductive Step : State → State → Prop where
  /-- `reconcile` adds the server, or the second half of a management action:
  a fresh generation, an empty source, one setup attempt (mcp/src/lib.rs:1014-1069,
  802-836). -/
  | add {s : State} (hr : s.running = none) (hc : s.closing = false) :
      Step s { s with
        gen := s.gen + 1
        running := some ⟨s.gen + 1, true, none, false, false⟩
        setups := upd s.setups (s.gen + 1) (s.setups (s.gen + 1) + 1)
        published := none }
  /-- `reconcile` removes an entry that has no connection (mcp/src/lib.rs:962-994;
  also lib.rs:800-801 and lib.rs:901-916): close the source, cancel the setup, abort the
  timer. The cancelled task still finishes; the timer may already have fired. -/
  | removeIdle {s : State} {e : Entry} (hr : s.running = some e) (hn : e.conn = none) :
      Step s { s with running := none, published := none }
  /-- The same with a connection: revoke it at once, spawn its close. -/
  | removeConn {s : State} {e : Entry} {c : Nat} (hr : s.running = some e) (hn : e.conn = some c) :
      Step s { s with
        running := none, published := none
        fenced := upd s.fenced c true, cleanup := upd s.cleanup c true }
  /-- `drive` leaves its loop (mcp/src/lib.rs:742); no server is added afterwards. -/
  | shutdown {s : State} : Step s { s with closing := true }
  /-- A setup of an obsolete generation returns a connection: revoke and close
  it (mcp/src/lib.rs:1242-1251; at shutdown mcp/src/lib.rs:919-928). -/
  | finishOkStale {s : State} {g : Nat} (hp : 0 < s.setups g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with
        setups := upd s.setups g (s.setups g - 1), nextConn := s.nextConn + 1
        fenced := upd s.fenced s.nextConn true, cleanup := upd s.cleanup s.nextConn true }
  /-- The current generation's setup returns a connection and its catalog is
  published (mcp/src/lib.rs:1252-1362). The code overwrites `entry.connection` and
  `entry.health` without looking at their old values. -/
  | finishOkPublish {s : State} {e : Entry} (monitored : Bool) (hr : s.running = some e)
      (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1), nextConn := s.nextConn + 1
        running := some { e with setup := false, conn := some s.nextConn, health := monitored }
        published := some s.nextConn }
  /-- The current generation's setup returns a connection that is not
  published: its fence was already closed (mcp/src/lib.rs:1266-1284) or the registry
  refused the set (mcp/src/lib.rs:1363-1380). Revoke, close, retry. -/
  | finishOkDiscard {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1), nextConn := s.nextConn + 1
        fenced := upd s.fenced s.nextConn true, cleanup := upd s.cleanup s.nextConn true
        running := some { e with setup := false, retry := true }
        retries := bump s.retries e }
  /-- A setup of an obsolete generation fails: nothing to do (mcp/src/lib.rs:1245-1251). -/
  | finishErrStale {s : State} {g : Nat} (hp : 0 < s.setups g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with setups := upd s.setups g (s.setups g - 1) }
  /-- The current setup fails; `schedule_retry` (mcp/src/lib.rs:1402-1403). -/
  | finishErrRetry {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1)
        running := some { e with setup := false, retry := true }
        retries := bump s.retries e }
  /-- The current setup needs authorization and a credential-change signal
  exists: a waiter is stored in `entry.retry` unconditionally (mcp/src/lib.rs:1404-1410). -/
  | finishErrAuthWait {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1)
        running := some { e with setup := false, retry := true }
        retries := upd s.retries e.gen (s.retries e.gen + 1) }
  /-- The current setup needs authorization and nothing will retry it. -/
  | finishErrAuthIdle {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1)
        running := some { e with setup := false } }
  /-- `unhealthy_generation` (mcp/src/lib.rs:1484-1534), reported by the entry's health
  task or after a refused replacement catalog (mcp/src/lib.rs:768-778): revoke and
  close the connection, empty the source, retry. -/
  | unhealthyConn {s : State} {e : Entry} {c : Nat} (hr : s.running = some e)
      (hh : e.health = true) (hc : e.conn = some c) :
      Step s { s with
        running := some { e with health := false, conn := none, retry := true }
        retries := bump s.retries e
        fenced := upd s.fenced c true, cleanup := upd s.cleanup c true
        published := none }
  /-- The same code path when `entry.connection` is already `None`. -/
  | unhealthyNoConn {s : State} {e : Entry} (hr : s.running = some e)
      (hh : e.health = true) (hc : e.conn = none) :
      Step s { s with
        running := some { e with health := false, retry := true }
        retries := bump s.retries e
        published := none }
  /-- `retry_generation` for the current generation (mcp/src/lib.rs:1117-1144). The
  code starts a setup without looking at `entry.setup` or `entry.connection`. -/
  | retryFire {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.retries e.gen) :
      Step s { s with
        retries := upd s.retries e.gen (s.retries e.gen - 1)
        running := some { e with retry := false, setup := true }
        setups := upd s.setups e.gen (s.setups e.gen + 1) }
  /-- A timer of an obsolete generation fires: ignored (mcp/src/lib.rs:1126-1131). -/
  | retryStale {s : State} {g : Nat} (hp : 0 < s.retries g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with retries := upd s.retries g (s.retries g - 1) }
  /-- A replacement catalog of the current connection is published under its
  fence (mcp/src/lib.rs:767-770, 1417-1453; `while_live`, mcp/src/lib.rs:142-145). -/
  | catalog {s : State} {e : Entry} {c : Nat} (hr : s.running = some e) (hc : e.conn = some c)
      (hf : s.fenced c = false) :
      Step s { s with published := some c }
  /-- A connection fences itself: its process exited, a call failed or timed
  out, a refresh failed (mcp/src/stdio.rs:231-256, 505, 277). -/
  | selfFence {s : State} (c : Nat) (h : c < s.nextConn) :
      Step s { s with fenced := upd s.fenced c true }

/-- `drive` before its first `reconcile` (mcp/src/lib.rs:703-716). -/
def init : State where
  gen := 0
  running := none
  closing := false
  setups := fun _ => 0
  retries := fun _ => 0
  nextConn := 0
  fenced := fun _ => false
  cleanup := fun _ => false
  published := none

/-- Proof-side: states reachable from `init`. -/
inductive Reachable : State → Prop where
  | init : Reachable init
  | step {s s' : State} : Reachable s → Step s s' → Reachable s'

/-- Proof-side: the inductive invariant. -/
structure Inv (s : State) : Prop where
  gen_eq : ∀ e, s.running = some e → e.gen = s.gen
  future : ∀ g, s.gen < g → s.setups g = 0 ∧ s.retries g = 0
  /-- Exactly the entry's own setup attempt carries the current generation. -/
  setups_cur : ∀ e, s.running = some e → s.setups e.gen = (if e.setup = true then 1 else 0)
  /-- Exactly the entry's own timer carries the current generation. -/
  retries_cur : ∀ e, s.running = some e → s.retries e.gen = (if e.retry = true then 1 else 0)
  flags : ∀ e, s.running = some e →
    (e.setup = true → e.conn = none ∧ e.health = false ∧ e.retry = false) ∧
    (e.retry = true → e.conn = none ∧ e.health = false) ∧
    (e.health = true → e.conn ≠ none)
  conn_ok : ∀ e c, s.running = some e → e.conn = some c → c < s.nextConn ∧ s.cleanup c = false
  /-- Every connection ever established is the entry's, or is being closed. -/
  owned : ∀ c, c < s.nextConn → (∃ e, s.running = some e ∧ e.conn = some c) ∨ s.cleanup c = true
  fresh : ∀ c, s.nextConn ≤ c → s.fenced c = false ∧ s.cleanup c = false
  clean_fenced : ∀ c, s.cleanup c = true → s.fenced c = true
  pub : ∀ c, s.published = some c → ∃ e, s.running = some e ∧ e.conn = some c

theorem inv_init : Inv init := by
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro e he; cases he
  · intro g _; exact ⟨rfl, rfl⟩
  · intro e he; cases he
  · intro e he; cases he
  · intro e he; cases he
  · intro e c he; cases he
  · intro c hc; exact absurd hc (Nat.not_lt_zero c)
  · intro c _; exact ⟨rfl, rfl⟩
  · intro c hc; cases hc
  · intro c hc; cases hc

/-- What the invariant says about an entry whose setup attempt is in flight. -/
theorem setup_in_flight {s : State} (hi : Inv s) {e : Entry} (hr : s.running = some e)
    (hp : 0 < s.setups e.gen) :
    e.setup = true ∧ e.conn = none ∧ e.health = false ∧ e.retry = false ∧
      s.setups e.gen = 1 ∧ s.retries e.gen = 0 := by
  have h3 := hi.setups_cur e hr
  have hsetup : e.setup = true := by
    cases hs : e.setup with
    | true => rfl
    | false => rw [hs] at h3; simp at h3; omega
  have hf := (hi.flags e hr).1 hsetup
  have h4 := hi.retries_cur e hr
  rw [hsetup] at h3
  rw [hf.2.2] at h4
  exact ⟨hsetup, hf.1, hf.2.1, hf.2.2, by simpa using h3, by simpa using h4⟩

/-- What the invariant says about an entry whose retry timer can fire. -/
theorem retry_pending {s : State} (hi : Inv s) {e : Entry} (hr : s.running = some e)
    (hp : 0 < s.retries e.gen) :
    e.retry = true ∧ e.conn = none ∧ e.health = false ∧ e.setup = false ∧
      s.retries e.gen = 1 ∧ s.setups e.gen = 0 := by
  have h4 := hi.retries_cur e hr
  have hretry : e.retry = true := by
    cases hs : e.retry with
    | true => rfl
    | false => rw [hs] at h4; simp at h4; omega
  have hf := (hi.flags e hr).2.1 hretry
  have hsetup : e.setup = false := by
    cases hs : e.setup with
    | false => rfl
    | true =>
      have := ((hi.flags e hr).1 hs).2.2
      rw [hretry] at this; cases this
  have h3 := hi.setups_cur e hr
  rw [hretry] at h4
  rw [hsetup] at h3
  exact ⟨hretry, hf.1, hf.2, hsetup, by simpa using h4, by simpa using h3⟩

/-- Discarding a fresh connection (revoke, spawn close) keeps `owned`. -/
theorem owned_discard {s : State} (hi : Inv s)
    (hnone : ∀ e c, s.running = some e → e.conn = some c → False) :
    ∀ c, c < s.nextConn + 1 → upd s.cleanup s.nextConn true c = true := by
  intro c hc
  by_cases hcn : c = s.nextConn
  · subst hcn; exact upd_same _ _ _
  · rw [upd_other _ _ _ _ hcn]
    rcases hi.owned c (by omega) with ⟨e, he, hce⟩ | h
    · exact (hnone e c he hce).elim
    · exact h

theorem fresh_after_alloc {s : State} (hi : Inv s) :
    ∀ c, s.nextConn + 1 ≤ c →
      upd s.fenced s.nextConn true c = false ∧ upd s.cleanup s.nextConn true c = false := by
  intro c hc
  rw [upd_other _ _ _ _ (by omega), upd_other _ _ _ _ (by omega)]
  exact hi.fresh c (by omega)

theorem clean_fenced_upd {s : State} (hi : Inv s) (k : Nat) :
    ∀ c, upd s.cleanup k true c = true → upd s.fenced k true c = true := by
  intro c h
  by_cases hck : c = k
  · subst hck; exact upd_same _ _ _
  · rw [upd_other _ _ _ _ hck] at h
    rw [upd_other _ _ _ _ hck]
    exact hi.clean_fenced c h

theorem inv_step {s s' : State} (hi : Inv s) (hs : Step s s') : Inv s' := by
  cases hs with
  | add hr hc =>
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e he; cases he; rfl
    · intro g hg
      have hg' : s.gen + 1 < g := hg
      have := hi.future g (by omega)
      refine ⟨?_, this.2⟩
      show upd s.setups (s.gen + 1) (s.setups (s.gen + 1) + 1) g = 0
      rw [upd_other _ _ _ _ (by omega)]; exact this.1
    · intro e he; cases he
      show upd s.setups (s.gen + 1) (s.setups (s.gen + 1) + 1) (s.gen + 1) = _
      rw [upd_same, (hi.future (s.gen + 1) (by omega)).1]; rfl
    · intro e he; cases he
      show s.retries (s.gen + 1) = _
      rw [(hi.future (s.gen + 1) (by omega)).2]; rfl
    · intro e he; cases he
      exact ⟨fun _ => ⟨rfl, rfl, rfl⟩, fun h => (by cases h), fun h => by cases h⟩
    · intro e c he hce; cases he; cases hce
    · intro c hcl
      rcases hi.owned c hcl with ⟨e, he, _⟩ | h
      · rw [hr] at he; cases he
      · exact Or.inr h
    · intro c h; cases h
  | @removeIdle e hr hn =>
    refine ⟨?_, hi.future, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' c he'; cases he'
    · intro c hcl
      rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
      · rw [hr] at he'; cases he'; rw [hn] at hce; cases hce
      · exact Or.inr h
    · intro c h; cases h
  | @removeConn e c0 hr hn =>
    have hc0 := hi.conn_ok e c0 hr hn
    refine ⟨?_, hi.future, ?_, ?_, ?_, ?_, ?_, ?_, clean_fenced_upd hi c0, ?_⟩
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' he'; cases he'
    · intro e' c he'; cases he'
    · intro c hcl
      right
      show upd s.cleanup c0 true c = true
      by_cases hcc : c = c0
      · subst hcc; exact upd_same _ _ _
      · rw [upd_other _ _ _ _ hcc]
        rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
        · rw [hr] at he'; cases he'; rw [hn] at hce; cases hce; exact absurd rfl hcc
        · exact h
    · intro c hcl
      have hcl' : s.nextConn ≤ c := hcl
      show upd s.fenced c0 true c = false ∧ upd s.cleanup c0 true c = false
      rw [upd_other _ _ _ _ (by omega), upd_other _ _ _ _ (by omega)]
      exact hi.fresh c hcl'
    · intro c h; cases h
  | shutdown =>
    exact ⟨hi.gen_eq, hi.future, hi.setups_cur, hi.retries_cur, hi.flags, hi.conn_ok, hi.owned,
      hi.fresh, hi.clean_fenced, hi.pub⟩
  | @finishOkStale g hp hst =>
    refine ⟨hi.gen_eq, ?_, ?_, hi.retries_cur, hi.flags, ?_, ?_, fresh_after_alloc hi,
      clean_fenced_upd hi s.nextConn, hi.pub⟩
    · intro g' hg'
      have := hi.future g' hg'
      refine ⟨?_, this.2⟩
      show upd s.setups g (s.setups g - 1) g' = 0
      by_cases hgg : g' = g
      · subst hgg; rw [upd_same]; omega
      · rw [upd_other _ _ _ _ hgg]; exact this.1
    · intro e he
      show upd s.setups g (s.setups g - 1) e.gen = _
      rw [upd_other _ _ _ _ (hst e he)]; exact hi.setups_cur e he
    · intro e c he hce
      have := hi.conn_ok e c he hce
      refine ⟨Nat.lt_succ_of_lt this.1, ?_⟩
      show upd s.cleanup s.nextConn true c = false
      rw [upd_other _ _ _ _ (by omega)]; exact this.2
    · intro c hcl
      have hcl' : c < s.nextConn + 1 := hcl
      by_cases hcn : c = s.nextConn
      · right; subst hcn; exact upd_same _ _ _
      · rcases hi.owned c (by omega) with h | h
        · exact Or.inl h
        · right
          show upd s.cleanup s.nextConn true c = true
          rw [upd_other _ _ _ _ hcn]; exact h
  | @finishOkPublish e monitored hr hp =>
    obtain ⟨hsetup, hconn, hhealth, hretry, hs1, hr0⟩ := setup_in_flight hi hr hp
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, this.2⟩
      show upd s.setups e.gen (s.setups e.gen - 1) g = 0
      rw [upd_other _ _ _ _ (by omega)]; exact this.1
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen - 1) e.gen = _
      rw [upd_same, hs1]; rfl
    · intro e' he'; cases he'
      exact hi.retries_cur e hr
    · intro e' he'; cases he'
      refine ⟨fun h => (by cases h), ?_, fun _ h => by cases h⟩
      intro h
      have h' : e.retry = true := h
      rw [hretry] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : some s.nextConn = some c := hce
      cases hce'
      exact ⟨Nat.lt_succ_self _, (hi.fresh s.nextConn (Nat.le_refl _)).2⟩
    · intro c hcl
      have hcl' : c < s.nextConn + 1 := hcl
      by_cases hcn : c = s.nextConn
      · left; exact ⟨_, rfl, by rw [hcn]⟩
      · right
        rcases hi.owned c (by omega) with ⟨e', he', hce⟩ | h
        · rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
        · exact h
    · intro c hcl
      have hcl' : s.nextConn + 1 ≤ c := hcl
      exact hi.fresh c (by omega)
    · intro c h
      have h' : some s.nextConn = some c := h
      cases h'
      exact ⟨_, rfl, rfl⟩
  | @finishOkDiscard e hr hp =>
    obtain ⟨hsetup, hconn, hhealth, hretry, hs1, hr0⟩ := setup_in_flight hi hr hp
    have hgen := hi.gen_eq e hr
    have hnone : ∀ e' c, s.running = some e' → e'.conn = some c → False := by
      intro e' c he' hce; rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, fresh_after_alloc hi, clean_fenced_upd hi s.nextConn, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, ?_⟩
      · show upd s.setups e.gen (s.setups e.gen - 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.1
      · show bump s.retries e g = 0
        rw [bump_false hretry, upd_other _ _ _ _ (by omega)]; exact this.2
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen - 1) e.gen = _
      rw [upd_same, hs1]; rfl
    · intro e' he'; cases he'
      show bump s.retries e e.gen = _
      rw [bump_false hretry, upd_same, hr0]; rfl
    · intro e' he'; cases he'
      refine ⟨fun h => (by cases h), fun _ => ⟨hconn, hhealth⟩, ?_⟩
      intro h
      have h' : e.health = true := h
      rw [hhealth] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : e.conn = some c := hce
      rw [hconn] at hce'; cases hce'
    · intro c hcl; exact Or.inr (owned_discard hi hnone c hcl)
    · intro c h
      obtain ⟨e', he', hce⟩ := hi.pub c h
      exact (hnone e' c he' hce).elim
  | @finishErrStale g hp hst =>
    refine ⟨hi.gen_eq, ?_, ?_, hi.retries_cur, hi.flags, hi.conn_ok, hi.owned, hi.fresh,
      hi.clean_fenced, hi.pub⟩
    · intro g' hg'
      have := hi.future g' hg'
      refine ⟨?_, this.2⟩
      show upd s.setups g (s.setups g - 1) g' = 0
      by_cases hgg : g' = g
      · subst hgg; rw [upd_same]; omega
      · rw [upd_other _ _ _ _ hgg]; exact this.1
    · intro e he
      show upd s.setups g (s.setups g - 1) e.gen = _
      rw [upd_other _ _ _ _ (hst e he)]; exact hi.setups_cur e he
  | @finishErrRetry e hr hp =>
    obtain ⟨hsetup, hconn, hhealth, hretry, hs1, hr0⟩ := setup_in_flight hi hr hp
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, ?_⟩
      · show upd s.setups e.gen (s.setups e.gen - 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.1
      · show bump s.retries e g = 0
        rw [bump_false hretry, upd_other _ _ _ _ (by omega)]; exact this.2
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen - 1) e.gen = _
      rw [upd_same, hs1]; rfl
    · intro e' he'; cases he'
      show bump s.retries e e.gen = _
      rw [bump_false hretry, upd_same, hr0]; rfl
    · intro e' he'; cases he'
      refine ⟨fun h => (by cases h), fun _ => ⟨hconn, hhealth⟩, ?_⟩
      intro h
      have h' : e.health = true := h
      rw [hhealth] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : e.conn = some c := hce
      rw [hconn] at hce'; cases hce'
    · intro c hcl
      rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
      · rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
      · exact Or.inr h
    · intro c h
      obtain ⟨e', he', hce⟩ := hi.pub c h
      rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
  | @finishErrAuthWait e hr hp =>
    obtain ⟨hsetup, hconn, hhealth, hretry, hs1, hr0⟩ := setup_in_flight hi hr hp
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, ?_⟩
      · show upd s.setups e.gen (s.setups e.gen - 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.1
      · show upd s.retries e.gen (s.retries e.gen + 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.2
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen - 1) e.gen = _
      rw [upd_same, hs1]; rfl
    · intro e' he'; cases he'
      show upd s.retries e.gen (s.retries e.gen + 1) e.gen = _
      rw [upd_same, hr0]; rfl
    · intro e' he'; cases he'
      refine ⟨fun h => (by cases h), fun _ => ⟨hconn, hhealth⟩, ?_⟩
      intro h
      have h' : e.health = true := h
      rw [hhealth] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : e.conn = some c := hce
      rw [hconn] at hce'; cases hce'
    · intro c hcl
      rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
      · rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
      · exact Or.inr h
    · intro c h
      obtain ⟨e', he', hce⟩ := hi.pub c h
      rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
  | @finishErrAuthIdle e hr hp =>
    obtain ⟨hsetup, hconn, hhealth, hretry, hs1, hr0⟩ := setup_in_flight hi hr hp
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, this.2⟩
      show upd s.setups e.gen (s.setups e.gen - 1) g = 0
      rw [upd_other _ _ _ _ (by omega)]; exact this.1
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen - 1) e.gen = _
      rw [upd_same, hs1]; rfl
    · intro e' he'; cases he'
      exact hi.retries_cur e hr
    · intro e' he'; cases he'
      refine ⟨fun h => (by cases h), ?_, ?_⟩
      · intro h
        have h' : e.retry = true := h
        rw [hretry] at h'; cases h'
      · intro h
        have h' : e.health = true := h
        rw [hhealth] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : e.conn = some c := hce
      rw [hconn] at hce'; cases hce'
    · intro c hcl
      rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
      · rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
      · exact Or.inr h
    · intro c h
      obtain ⟨e', he', hce⟩ := hi.pub c h
      rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
  | @unhealthyConn e c0 hr hh hc =>
    have hf := hi.flags e hr
    have hc0 := hi.conn_ok e c0 hr hc
    have hsetup : e.setup = false := by
      cases hs : e.setup with
      | false => rfl
      | true => have := (hf.1 hs).2.1; rw [hh] at this; cases this
    have hretry : e.retry = false := by
      cases hs : e.retry with
      | false => rfl
      | true => have := (hf.2.1 hs).2; rw [hh] at this; cases this
    have hr0 : s.retries e.gen = 0 := by
      have := hi.retries_cur e hr; rw [hretry] at this; simpa using this
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, clean_fenced_upd hi c0, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨this.1, ?_⟩
      show bump s.retries e g = 0
      rw [bump_false hretry, upd_other _ _ _ _ (by omega)]; exact this.2
    · intro e' he'; cases he'
      exact hi.setups_cur e hr
    · intro e' he'; cases he'
      show bump s.retries e e.gen = _
      rw [bump_false hretry, upd_same, hr0]; rfl
    · intro e' he'; cases he'
      refine ⟨?_, fun _ => ⟨rfl, rfl⟩, fun h => by cases h⟩
      intro h
      have h' : e.setup = true := h
      rw [hsetup] at h'; cases h'
    · intro e' c he' hce; cases he'; cases hce
    · intro c hcl
      right
      show upd s.cleanup c0 true c = true
      by_cases hcc : c = c0
      · subst hcc; exact upd_same _ _ _
      · rw [upd_other _ _ _ _ hcc]
        rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
        · rw [hr] at he'; cases he'; rw [hc] at hce; cases hce; exact absurd rfl hcc
        · exact h
    · intro c hcl
      have hcl' : s.nextConn ≤ c := hcl
      show upd s.fenced c0 true c = false ∧ upd s.cleanup c0 true c = false
      rw [upd_other _ _ _ _ (by omega), upd_other _ _ _ _ (by omega)]
      exact hi.fresh c hcl'
    · intro c h; cases h
  | @unhealthyNoConn e hr hh hc =>
    exact absurd hc ((hi.flags e hr).2.2 hh)
  | @retryFire e hr hp =>
    obtain ⟨hretry, hconn, hhealth, hsetup, hr1, hs0⟩ := retry_pending hi hr hp
    have hgen := hi.gen_eq e hr
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, hi.fresh, hi.clean_fenced, ?_⟩
    · intro e' he'; cases he'; exact hgen
    · intro g hg
      have hg' : s.gen < g := hg
      have := hi.future g hg
      refine ⟨?_, ?_⟩
      · show upd s.setups e.gen (s.setups e.gen + 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.1
      · show upd s.retries e.gen (s.retries e.gen - 1) g = 0
        rw [upd_other _ _ _ _ (by omega)]; exact this.2
    · intro e' he'; cases he'
      show upd s.setups e.gen (s.setups e.gen + 1) e.gen = _
      rw [upd_same, hs0]; rfl
    · intro e' he'; cases he'
      show upd s.retries e.gen (s.retries e.gen - 1) e.gen = _
      rw [upd_same, hr1]; rfl
    · intro e' he'; cases he'
      refine ⟨fun _ => ⟨hconn, hhealth, rfl⟩, fun h => (by cases h), ?_⟩
      intro h
      have h' : e.health = true := h
      rw [hhealth] at h'; cases h'
    · intro e' c he' hce; cases he'
      have hce' : e.conn = some c := hce
      rw [hconn] at hce'; cases hce'
    · intro c hcl
      rcases hi.owned c hcl with ⟨e', he', hce⟩ | h
      · rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
      · exact Or.inr h
    · intro c h
      obtain ⟨e', he', hce⟩ := hi.pub c h
      rw [hr] at he'; cases he'; rw [hconn] at hce; cases hce
  | @retryStale g hp hst =>
    refine ⟨hi.gen_eq, ?_, hi.setups_cur, ?_, hi.flags, hi.conn_ok, hi.owned, hi.fresh,
      hi.clean_fenced, hi.pub⟩
    · intro g' hg'
      have := hi.future g' hg'
      refine ⟨this.1, ?_⟩
      show upd s.retries g (s.retries g - 1) g' = 0
      by_cases hgg : g' = g
      · subst hgg; rw [upd_same]; omega
      · rw [upd_other _ _ _ _ hgg]; exact this.2
    · intro e he
      show upd s.retries g (s.retries g - 1) e.gen = _
      rw [upd_other _ _ _ _ (hst e he)]; exact hi.retries_cur e he
  | @catalog e c hr hc hf =>
    refine ⟨hi.gen_eq, hi.future, hi.setups_cur, hi.retries_cur, hi.flags, hi.conn_ok, hi.owned,
      hi.fresh, hi.clean_fenced, ?_⟩
    intro c' h
    have h' : some c = some c' := h
    cases h'
    exact ⟨e, hr, hc⟩
  | selfFence c h =>
    refine ⟨hi.gen_eq, hi.future, hi.setups_cur, hi.retries_cur, hi.flags, hi.conn_ok, hi.owned,
      ?_, ?_, hi.pub⟩
    · intro c' hc'
      have hc'' : s.nextConn ≤ c' := hc'
      refine ⟨?_, (hi.fresh c' hc'').2⟩
      show upd s.fenced c true c' = false
      rw [upd_other _ _ _ _ (by omega)]; exact (hi.fresh c' hc'').1
    · intro c' hcl
      show upd s.fenced c true c' = true
      by_cases hcc : c' = c
      · subst hcc; exact upd_same _ _ _
      · rw [upd_other _ _ _ _ hcc]; exact hi.clean_fenced c' hcl

theorem inv_of_reachable {s : State} (h : Reachable s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact inv_step ih hs

/-! ## Safety theorems -/

/-- **No connection is dropped on the floor.** Every connection a connector
ever handed back is the entry's current connection, or a `connection.close()`
job has been spawned for it. This is the reconciler's half of "no orphaned
subprocess"; the other half is what `close()` itself does
(`crates/mcp/src/stdio.rs:560-570, 688-731`), which is *not* modelled here. -/
theorem connection_owned_or_closing {s : State} (h : Reachable s) {c : Nat} (hc : c < s.nextConn) :
    (∃ e, s.running = some e ∧ e.conn = some c) ∨ s.cleanup c = true :=
  (inv_of_reachable h).owned c hc

/-- **At most one connection per server is not being closed.** -/
theorem at_most_one_live_connection {s : State} (h : Reachable s) {c c' : Nat}
    (hc : c < s.nextConn) (hc' : c' < s.nextConn) (hn : s.cleanup c = false)
    (hn' : s.cleanup c' = false) : c = c' := by
  have hi := inv_of_reachable h
  rcases hi.owned c hc with ⟨e, he, hce⟩ | hcl
  · rcases hi.owned c' hc' with ⟨e', he', hce'⟩ | hcl'
    · rw [he] at he'; cases he'; rw [hce] at hce'; cases hce'; rfl
    · rw [hn'] at hcl'; cases hcl'
  · rw [hn] at hcl; cases hcl

/-- **What is published belongs to the current connection of the current
generation**, and that connection has not been handed to cleanup. An obsolete
generation, or an earlier connection of the same generation, never has tools in
the registry. -/
theorem published_is_current {s : State} (h : Reachable s) {c : Nat} (hp : s.published = some c) :
    ∃ e, s.running = some e ∧ e.gen = s.gen ∧ e.conn = some c ∧ s.cleanup c = false := by
  have hi := inv_of_reachable h
  obtain ⟨e, he, hce⟩ := hi.pub c hp
  exact ⟨e, he, hi.gen_eq e he, hce, (hi.conn_ok e c he hce).2⟩

/-- **A connection the reconciler revoked is never published again.** -/
theorem revoked_connection_never_published {s : State} (h : Reachable s) {c : Nat}
    (hc : s.cleanup c = true) : s.published ≠ some c := by
  intro hp
  obtain ⟨_, _, _, _, hn⟩ := published_is_current h hp
  rw [hc] at hn; cases hn

/-- **Only an unfenced connection is published.** A step that makes a
connection's catalog current does so while its fence is open; a connection that
fenced itself earlier publishes nothing (`while_live`, mcp/src/lib.rs:142-145, 1449-1452;
the initial check, mcp/src/lib.rs:1263-1284). -/
theorem publish_requires_unfenced {s s' : State} (h : Reachable s) (hs : Step s s') {c : Nat}
    (hp : s'.published = some c) : s.published = some c ∨ s.fenced c = false := by
  have hi := inv_of_reachable h
  cases hs with
  | add _ _ => cases hp
  | removeIdle _ _ => cases hp
  | removeConn _ _ => cases hp
  | shutdown => exact Or.inl hp
  | finishOkStale _ _ => exact Or.inl hp
  | finishOkPublish monitored hr hpos =>
    right
    have hp' : some s.nextConn = some c := hp
    cases hp'
    exact (hi.fresh s.nextConn (Nat.le_refl _)).1
  | finishOkDiscard _ _ => exact Or.inl hp
  | finishErrStale _ _ => exact Or.inl hp
  | finishErrRetry _ _ => exact Or.inl hp
  | finishErrAuthWait _ _ => exact Or.inl hp
  | finishErrAuthIdle _ _ => exact Or.inl hp
  | unhealthyConn _ _ _ => cases hp
  | unhealthyNoConn _ _ _ => cases hp
  | retryFire _ _ => exact Or.inl hp
  | retryStale _ _ => exact Or.inl hp
  | @catalog e c' hr hc hf =>
    right
    have hp' : some c' = some c := hp
    cases hp'
    exact hf
  | selfFence c' hlt => exact Or.inl hp

/-- **Removal is a synchronous fence.** The step that removes a server leaves
nothing published, and its connection revoked with a close under way, before
anything else can run (mcp/src/lib.rs:962-994). -/
theorem removal_fences {s s' : State} (hs : Step s s') {e : Entry} {c : Nat}
    (hr : s.running = some e) (hn : e.conn = some c) (hgone : s'.running = none) :
    s'.published = none ∧ s'.fenced c = true ∧ s'.cleanup c = true := by
  cases hs with
  | add hr' _ => cases hgone
  | @removeIdle e' hr' hn' =>
    rw [hr] at hr'; cases hr'; rw [hn] at hn'; cases hn'
  | @removeConn e' c' hr' hn' =>
    rw [hr] at hr'; cases hr'; rw [hn] at hn'; cases hn'
    exact ⟨rfl, upd_same _ _ _, upd_same _ _ _⟩
  | shutdown => have : s.running = none := hgone; rw [hr] at this; cases this
  | finishOkStale _ _ => have : s.running = none := hgone; rw [hr] at this; cases this
  | finishOkPublish _ _ _ => cases hgone
  | finishOkDiscard _ _ => cases hgone
  | finishErrStale _ _ => have : s.running = none := hgone; rw [hr] at this; cases this
  | finishErrRetry _ _ => cases hgone
  | finishErrAuthWait _ _ => cases hgone
  | finishErrAuthIdle _ _ => cases hgone
  | unhealthyConn _ _ _ => cases hgone
  | unhealthyNoConn _ _ _ => cases hgone
  | retryFire _ _ => cases hgone
  | retryStale _ _ => have : s.running = none := hgone; rw [hr] at this; cases this
  | catalog _ _ _ => have : s.running = none := hgone; rw [hr] at this; cases this
  | selfFence _ _ => have : s.running = none := hgone; rw [hr] at this; cases this

/-- **One setup attempt per generation.** At most one in-flight setup carries
the current generation, and exactly when the entry says so. Hence the
unconditional overwrites of `entry.connection` / `entry.health` in `finish`
(mcp/src/lib.rs:1298, 1347) and of `entry.retry` (mcp/src/lib.rs:1407) never discard a live
connection, health task or timer. -/
theorem one_setup_per_generation {s : State} (h : Reachable s) {e : Entry}
    (hr : s.running = some e) : s.setups e.gen = (if e.setup = true then 1 else 0) :=
  (inv_of_reachable h).setups_cur e hr

/-- A setup in flight for the current generation means there is no connection,
no health task and no retry timer to lose. -/
theorem setup_excludes_connection {s : State} (h : Reachable s) {e : Entry}
    (hr : s.running = some e) (hs : e.setup = true) :
    e.conn = none ∧ e.health = false ∧ e.retry = false :=
  ((inv_of_reachable h).flags e hr).1 hs

/-- **Shutdown closes everything.** Once no entry is running, every connection
ever established has a close job; `drive` then awaits all of them
(mcp/src/lib.rs:935). -/
theorem stopped_all_connections_closing {s : State} (h : Reachable s) (hr : s.running = none)
    {c : Nat} (hc : c < s.nextConn) : s.cleanup c = true := by
  rcases (inv_of_reachable h).owned c hc with ⟨e, he, _⟩ | hcl
  · rw [hr] at he; cases he
  · exact hcl

/-- After `drive` left its loop and dropped its entries, no entry appears
again: later setups only return connections that are revoked and closed at
once. -/
theorem stays_stopped {s s' : State} (hs : Step s s') (hc : s.closing = true)
    (hr : s.running = none) : s'.closing = true ∧ s'.running = none := by
  cases hs with
  | add _ hc' => rw [hc] at hc'; cases hc'
  | removeIdle hr' _ => rw [hr] at hr'; cases hr'
  | removeConn hr' _ => rw [hr] at hr'; cases hr'
  | shutdown => exact ⟨rfl, hr⟩
  | finishOkStale _ _ => exact ⟨hc, hr⟩
  | finishOkPublish _ hr' _ => rw [hr] at hr'; cases hr'
  | finishOkDiscard hr' _ => rw [hr] at hr'; cases hr'
  | finishErrStale _ _ => exact ⟨hc, hr⟩
  | finishErrRetry hr' _ => rw [hr] at hr'; cases hr'
  | finishErrAuthWait hr' _ => rw [hr] at hr'; cases hr'
  | finishErrAuthIdle hr' _ => rw [hr] at hr'; cases hr'
  | unhealthyConn hr' _ _ => rw [hr] at hr'; cases hr'
  | unhealthyNoConn hr' _ _ => rw [hr] at hr'; cases hr'
  | retryFire hr' _ => rw [hr] at hr'; cases hr'
  | retryStale _ _ => exact ⟨hc, hr⟩
  | catalog hr' _ _ => rw [hr] at hr'; cases hr'
  | selfFence _ _ => exact ⟨hc, hr⟩

/-! ## Refutation: publication across mounts is not all-or-nothing

The daemon mounts one reconciler's sources into every conversation's registry
(`crates/mcp/src/shared.rs`). `Source::set` (mcp/src/shared.rs:242-260) stores the new
set, publishes it into each mount (`publish_all`, mcp/src/shared.rs:292-313) and returns
the *first* rejection while the other mounts keep what they were given. The
reconciler takes that `Err` as the failure of the generation and revokes the
connection (mcp/src/lib.rs:1285, 1363-1380; mcp/src/lib.rs:768-778 with lib.rs:1484-1534).

Reproduced against the code: `audit/config/repro/tests/mcp_mounts.rs`.
-/

namespace Mounts

/-- Two registries mounted on one hub (`mcp/src/shared.rs:23-48`). -/
structure State where
  /-- `entry.connection` (mcp/src/lib.rs:420). -/
  conn : Option Nat
  /-- `Connection::revoke` ran. -/
  fenced : Nat → Bool
  nextConn : Nat
  /-- `Published.tools` in the hub (mcp/src/shared.rs:35-39): what a later mount gets. -/
  hub : Option Nat
  /-- What registry `A` holds for the server. -/
  a : Option Nat
  /-- What registry `B` holds for the server. -/
  b : Option Nat
  /-- Registry `B` owns a name of the server's catalog, so `register_set` /
  `set` on it answers `DuplicateName` (core/src/tool.rs:2750-2765). -/
  collides : Bool

/-- `Source::set` (`mcp/src/shared.rs:242-260`) as the reconciler uses it in
`finish` and `unhealthy_generation` (`mcp/src/lib.rs:1285`, `mcp/src/lib.rs:1505`). -/
inductive Step : State → State → Prop where
  /-- A conversation whose registry owns a colliding name is opened. Mounting
  ignores the rejection (mcp/src/shared.rs:208-212). -/
  | openColliding {s : State} : Step s { s with collides := true }
  /-- A setup returns a connection and every mount accepts its catalog. -/
  | publish {s : State} (hn : s.conn = none) (hc : s.collides = false) :
      Step s { s with
        conn := some s.nextConn, nextConn := s.nextConn + 1
        hub := some s.nextConn, a := some s.nextConn, b := some s.nextConn }
  /-- A setup returns a connection; `B` refuses its catalog. The hub has
  stored the set (mcp/src/shared.rs:257) and `A` has it (mcp/src/shared.rs:299-301); `set`
  returns the rejection (mcp/src/shared.rs:292-313); `finish` revokes the connection
  and leaves `entry.connection` empty (mcp/src/lib.rs:1363-1380). -/
  | publishRejected {s : State} (hn : s.conn = none) (hc : s.collides = true) :
      Step s { s with
        nextConn := s.nextConn + 1
        hub := some s.nextConn, a := some s.nextConn
        fenced := upd s.fenced s.nextConn true }
  /-- `unhealthy_generation`: revoke, publish the empty set (never refused). -/
  | unhealthy {s : State} {c : Nat} (h : s.conn = some c) :
      Step s { s with
        conn := none, fenced := upd s.fenced c true, hub := none, a := none, b := none }

/-- `Hub::new` (`mcp/src/shared.rs:158-169`): nothing published, no registry that
collides. -/
def init : State where
  conn := none
  fenced := fun _ => false
  nextConn := 0
  hub := none
  a := none
  b := none
  collides := false

/-- Proof-side: states reachable from `init`. -/
inductive Reachable : State → Prop where
  | init : Reachable init
  | step {s s' : State} : Reachable s → Step s s' → Reachable s'

/-- **Refuted: `published_is_current` does not hold per mount.** A reachable
state in which registry `A` holds the catalog of a connection that is revoked
and is not the entry's connection; the hub holds it too, so a registry mounted
later receives it as well. Trace: `openColliding`, `publishRejected`. -/
theorem collision_leaves_revoked_tools_published :
    ∃ s c, Reachable s ∧ s.a = some c ∧ s.hub = some c ∧ s.fenced c = true ∧ s.conn = none := by
  have r0 : Reachable init := Reachable.init
  have r1 := Reachable.step r0 (Step.openColliding (s := init))
  have r2 := Reachable.step r1 (Step.publishRejected rfl rfl)
  exact ⟨_, 0, r2, rfl, rfl, by simp [init, upd], rfl⟩

/-- **Without a colliding mount the mounts agree** and hold only the current
connection's catalog: the single-registry theorems above then apply to every
mount. -/
theorem without_collision_mounts_agree {s : State} (h : Reachable s) (hc : s.collides = false) :
    s.a = s.hub ∧ s.b = s.hub ∧ ∀ c, s.hub = some c → s.conn = some c := by
  induction h with
  | init => exact ⟨rfl, rfl, fun c hc' => by cases hc'⟩
  | step _ hs ih =>
    cases hs with
    | openColliding => cases hc
    | publish hn hc' =>
      refine ⟨rfl, rfl, ?_⟩
      intro c hc''
      exact hc''
    | publishRejected hn hc' =>
      have : true = false := hc'.symm.trans hc
      cases this
    | unhealthy h' => exact ⟨rfl, rfl, fun c hc' => by cases hc'⟩

end Mounts

/-! ## The boundary of "a revoked server serves no call"

`StdioConnection::call` (mcp/src/stdio.rs:457-514) checks `closed`, then hands the
request to the SDK peer; `revoke` (mcp/src/stdio.rs:537-558) sets `closed`. The check and
the hand-over are two steps.
-/

namespace Call

/-- One stdio connection as its callers see it (`mcp/src/stdio.rs:427-438`). -/
structure State where
  /-- `StdioConnection.closed` (mcp/src/stdio.rs:428, 539). -/
  closed : Bool
  /-- Calls past the check at mcp/src/stdio.rs:472 that have not reached mcp/src/stdio.rs:482. -/
  admitted : Nat
  /-- Ghost: `admitted` at the moment of the first `revoke`. -/
  atRevoke : Nat
  /-- Ghost: requests handed to the peer while `closed` was set. -/
  sentAfter : Nat

/-- The steps of `StdioConnection::call` (`mcp/src/stdio.rs:457-514`) and of
`revoke` (`mcp/src/stdio.rs:537-558`). -/
inductive Step : State → State → Prop where
  /-- The check passes (mcp/src/stdio.rs:458-474). -/
  | admit {s : State} (h : s.closed = false) : Step s { s with admitted := s.admitted + 1 }
  /-- The request is handed to the peer (mcp/src/stdio.rs:478-483). -/
  | send {s : State} (h : 0 < s.admitted) :
      Step s { s with
        admitted := s.admitted - 1
        sentAfter := s.sentAfter + (if s.closed = true then 1 else 0) }
  /-- `Connection::revoke` (mcp/src/stdio.rs:537-558). -/
  | revoke {s : State} :
      Step s { s with closed := true, atRevoke := if s.closed = true then s.atRevoke else s.admitted }

/-- A connection as `connect` returns it (`mcp/src/stdio.rs:189-200`): open, no
call in flight. -/
def init : State := { closed := false, admitted := 0, atRevoke := 0, sentAfter := 0 }

/-- Proof-side: states reachable from `init`. -/
inductive Reachable : State → Prop where
  | init : Reachable init
  | step {s s' : State} : Reachable s → Step s s' → Reachable s'

theorem inv {s : State} (h : Reachable s) :
    (s.closed = false → s.sentAfter = 0) ∧ (s.closed = true → s.sentAfter + s.admitted = s.atRevoke) := by
  induction h with
  | init => exact ⟨fun _ => rfl, fun h => by cases h⟩
  | @step s s' _ hs ih =>
    cases hs with
    | admit h =>
      refine ⟨ih.1, ?_⟩
      intro hc
      have hc' : s.closed = true := hc
      rw [h] at hc'; cases hc'
    | send h =>
      refine ⟨?_, ?_⟩
      · intro hc
        have hc' : s.closed = false := hc
        show s.sentAfter + (if s.closed = true then 1 else 0) = 0
        simp [hc', ih.1 hc']
      · intro hc
        have hc' : s.closed = true := hc
        have := ih.2 hc'
        show s.sentAfter + (if s.closed = true then 1 else 0) + (s.admitted - 1) = s.atRevoke
        simp [hc']
        omega
    | revoke =>
      refine ⟨fun h => (by cases h), ?_⟩
      intro _
      show s.sentAfter + s.admitted = (if s.closed = true then s.atRevoke else s.admitted)
      cases hc : s.closed with
      | true => simp; exact ih.2 hc
      | false => simp [ih.1 hc]

/-- **No call is admitted after revocation**: the count of admitted calls
never grows once `closed` is set. -/
theorem no_admission_after_revoke {s s' : State} (hs : Step s s') (hc : s.closed = true) :
    s'.admitted ≤ s.admitted ∧ s'.closed = true := by
  cases hs with
  | admit h => rw [hc] at h; cases h
  | send h => exact ⟨Nat.sub_le _ _, hc⟩
  | revoke => exact ⟨Nat.le_refl _, rfl⟩

/-- **At most the calls in flight at revocation reach the server afterwards.** -/
theorem sends_after_revoke_bounded {s : State} (h : Reachable s) : s.sentAfter ≤ s.atRevoke ∨ s.closed = false := by
  cases hc : s.closed with
  | false => exact Or.inr rfl
  | true =>
    left
    have := (inv h).2 hc
    omega

/-- **Refuted: "an invocation after removal never reaches the removed
subprocess"**, read as covering calls already past the check. Trace: `admit`,
`revoke`, `send`. -/
theorem send_after_revoke_reachable : ∃ s, Reachable s ∧ s.closed = true ∧ s.sentAfter = 1 := by
  have r0 : Reachable init := Reachable.init
  have r1 := Reachable.step r0 (Step.admit (s := init) rfl)
  have r2 := Reachable.step r1 Step.revoke
  have r3 := Reachable.step r2 (Step.send (by decide))
  exact ⟨_, r3, rfl, rfl⟩

end Call

end Bruh.Config.Mcp

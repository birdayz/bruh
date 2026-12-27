import Bruh.Config.Basic

/-!
# The MCP reconciler: generations, fencing, connection ownership

Model of the drive loop of `crates/mcp/src/lib.rs:697-950` for one configured
server id (`reconcile` lib.rs:953-1084, `start_setup` lib.rs:1117-1154, `schedule_retry`
lib.rs:1156-1168, `retry_generation` lib.rs:1170-1197, `finish` lib.rs:1285-1467, `publish_catalog`
lib.rs:1470-1518, `unhealthy_generation` lib.rs:1549-1599). Server ids are independent in the
code: a name that two servers share is refused by a registry, not by the
reconciler, and stays that mount's diagnostic (`Mounts` below). A rejected
publication is a catalog with one name twice, or a closed source
(`Source::set`, mcp/src/shared.rs:282-300).

Abstraction:

* A setup attempt (`Connector::connect` / `authorize` in the `setups` JoinSet) is
  an in-flight task tagged with the generation it was started for. It ends in
  `Ok(Connected)` or `Err`, whether or not it was asked to cancel. A panic
  caught by `setup_result` counts as `Err` for that same attempt
  (mcp/src/lib.rs:1090-1098, 1131-1152, 826-846). A cancelled or timed-out
  authorization preflight also ends in `Err`, before acquiring a connection
  (mcp/src/lib.rs:1100-1115).
* Every `Ok` yields a fresh connection, identified by a number. A connection is
  *fenced* once `Connection::revoke` ran (by the reconciler or by the connection
  itself: process exit, call failure, failed refresh) and has a *cleanup* once a
  `connection.close()` job was spawned into `cleanups`.
* `published` is the connection whose catalog the server's source currently
  holds in the host's hub (`Published.tools`, mcp/src/shared.rs:35-39); `none` is the
  empty set or a closed source. A registry mounted on the hub holds that
  catalog or, while it refuses one of its names, nothing: see `Mounts` below.
* Assumption `A-abort`: an `Unhealthy` report is only ever delivered by the
  entry's live health task. The one place that aborts a health task whose
  generation goes on (mcp/src/lib.rs:1563-1565) runs either after that task returned
  (it is the reporter) or while it awaits the publication acknowledgement
  (mcp/src/lib.rs:1389), where `AbortHandle::abort` cancels it without an output.
* Stale retry timers are *not* assumed away: an aborted timer that had already
  fired may still be joined, and is filtered by generation.
-/

namespace Bruh.Config.Mcp

open Bruh.Config (upd upd_same upd_other)

/-- `Running` (mcp/src/lib.rs:418-434), as far as ownership goes. -/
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

/-- One configured server id inside `drive` (`mcp/src/lib.rs:710-722`). -/
structure State where
  /-- `generations[id]` (mcp/src/lib.rs:712). -/
  gen : Nat
  /-- `running[id]` (mcp/src/lib.rs:711). -/
  running : Option Entry
  /-- `drive` has left its loop (mcp/src/lib.rs:749, 913). -/
  closing : Bool
  /-- Setup tasks in flight, per generation tag (`setups`, mcp/src/lib.rs:713). -/
  setups : Nat → Nat
  /-- Retry timers that can still be joined, per generation (`retries`, mcp/src/lib.rs:715). -/
  retries : Nat → Nat
  /-- Next unused connection number (model-only). -/
  nextConn : Nat
  /-- `Connection::revoke` has run for the connection (mcp/src/lib.rs:81, 142-145). -/
  fenced : Nat → Bool
  /-- A `connection.close()` job was spawned (`cleanups`, mcp/src/lib.rs:716). -/
  cleanup : Nat → Bool
  /-- The connection whose catalog the source publishes. -/
  published : Option Nat

/-- `schedule_retry` on the timers (mcp/src/lib.rs:1156-1168): nothing when one is pending. -/
def bump (retries : Nat → Nat) (e : Entry) : Nat → Nat :=
  if e.retry = true then retries else upd retries e.gen (retries e.gen + 1)

theorem bump_false {retries : Nat → Nat} {e : Entry} (h : e.retry = false) :
    bump retries e = upd retries e.gen (retries e.gen + 1) := by
  simp [bump, h]

/-- One iteration of the drive loop (`mcp/src/lib.rs:747-911`), or a step of a
connection. -/
inductive Step : State → State → Prop where
  /-- `reconcile` adds the server, or the second half of a management action:
  a fresh generation, an empty source, one setup attempt (mcp/src/lib.rs:1028-1083,
  809-850). -/
  | add {s : State} (hr : s.running = none) (hc : s.closing = false) :
      Step s { s with
        gen := s.gen + 1
        running := some ⟨s.gen + 1, true, none, false, false⟩
        setups := upd s.setups (s.gen + 1) (s.setups (s.gen + 1) + 1)
        published := none }
  /-- `reconcile` removes an entry that has no connection (mcp/src/lib.rs:976-1008;
  also lib.rs:807-808 and lib.rs:915-930): close the source, cancel the setup, abort the
  timer. The cancelled task still finishes; the timer may already have fired. -/
  | removeIdle {s : State} {e : Entry} (hr : s.running = some e) (hn : e.conn = none) :
      Step s { s with running := none, published := none }
  /-- The same with a connection: revoke it at once, spawn its close. -/
  | removeConn {s : State} {e : Entry} {c : Nat} (hr : s.running = some e) (hn : e.conn = some c) :
      Step s { s with
        running := none, published := none
        fenced := upd s.fenced c true, cleanup := upd s.cleanup c true }
  /-- `drive` leaves its loop (mcp/src/lib.rs:749); no server is added afterwards. -/
  | shutdown {s : State} : Step s { s with closing := true }
  /-- A setup of an obsolete generation returns a connection: revoke and close
  it (mcp/src/lib.rs:1295-1304; at shutdown mcp/src/lib.rs:933-942). -/
  | finishOkStale {s : State} {g : Nat} (hp : 0 < s.setups g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with
        setups := upd s.setups g (s.setups g - 1), nextConn := s.nextConn + 1
        fenced := upd s.fenced s.nextConn true, cleanup := upd s.cleanup s.nextConn true }
  /-- The current generation's setup returns a connection and its catalog is
  published (mcp/src/lib.rs:1305-1415). The code overwrites `entry.connection` and
  `entry.health` without looking at their old values. -/
  | finishOkPublish {s : State} {e : Entry} (monitored : Bool) (hr : s.running = some e)
      (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1), nextConn := s.nextConn + 1
        running := some { e with setup := false, conn := some s.nextConn, health := monitored }
        published := some s.nextConn }
  /-- The current generation's setup returns a connection that is not
  published: its fence was already closed (mcp/src/lib.rs:1319-1337) or `Source::set`
  refused the catalog (mcp/src/lib.rs:1416-1433), which it does for a name the catalog
  has twice and for a closed source (mcp/src/shared.rs:283-296). Revoke, close, retry. -/
  | finishOkDiscard {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1), nextConn := s.nextConn + 1
        fenced := upd s.fenced s.nextConn true, cleanup := upd s.cleanup s.nextConn true
        running := some { e with setup := false, retry := true }
        retries := bump s.retries e }
  /-- A setup of an obsolete generation fails: nothing to do (mcp/src/lib.rs:1298-1304). -/
  | finishErrStale {s : State} {g : Nat} (hp : 0 < s.setups g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with setups := upd s.setups g (s.setups g - 1) }
  /-- The current setup fails; `schedule_retry` (mcp/src/lib.rs:1455-1456). -/
  | finishErrRetry {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.setups e.gen) :
      Step s { s with
        setups := upd s.setups e.gen (s.setups e.gen - 1)
        running := some { e with setup := false, retry := true }
        retries := bump s.retries e }
  /-- The current setup needs authorization and a credential-change signal
  exists: a waiter is stored in `entry.retry` unconditionally (mcp/src/lib.rs:1457-1463). -/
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
  /-- `unhealthy_generation` (mcp/src/lib.rs:1549-1599), reported by the entry's health
  task or after a refused replacement catalog (mcp/src/lib.rs:775-785): revoke and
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
  /-- `retry_generation` for the current generation (mcp/src/lib.rs:1170-1197). The
  code starts a setup without looking at `entry.setup` or `entry.connection`. -/
  | retryFire {s : State} {e : Entry} (hr : s.running = some e) (hp : 0 < s.retries e.gen) :
      Step s { s with
        retries := upd s.retries e.gen (s.retries e.gen - 1)
        running := some { e with retry := false, setup := true }
        setups := upd s.setups e.gen (s.setups e.gen + 1) }
  /-- A timer of an obsolete generation fires: ignored (mcp/src/lib.rs:1179-1184). -/
  | retryStale {s : State} {g : Nat} (hp : 0 < s.retries g)
      (hst : ∀ e, s.running = some e → e.gen ≠ g) :
      Step s { s with retries := upd s.retries g (s.retries g - 1) }
  /-- A replacement catalog of the current connection is published under its
  fence (mcp/src/lib.rs:774-777, 1470-1518; `while_live`, mcp/src/lib.rs:147-150). -/
  | catalog {s : State} {e : Entry} {c : Nat} (hr : s.running = some e) (hc : e.conn = some c)
      (hf : s.fenced c = false) :
      Step s { s with published := some c }
  /-- A connection fences itself: its process exited, a call failed or timed
  out, a refresh failed (mcp/src/stdio.rs:222-247, 498, 269). -/
  | selfFence {s : State} (c : Nat) (h : c < s.nextConn) :
      Step s { s with fenced := upd s.fenced c true }

/-- `drive` before its first `reconcile` (mcp/src/lib.rs:710-723). -/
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
(`crates/mcp/src/stdio.rs:553-563, 677-708`), which is *not* modelled here. -/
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
the hub, nor in a registry mounted on it (`Mounts.held_catalog_is_current`). -/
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
fenced itself earlier publishes nothing (`while_live`, mcp/src/lib.rs:147-150, 1514-1517;
the initial check, mcp/src/lib.rs:1316-1337). -/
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
anything else can run (mcp/src/lib.rs:976-1008). -/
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
(mcp/src/lib.rs:1351, 1400) and of `entry.retry` (mcp/src/lib.rs:1460) never discard a live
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
(mcp/src/lib.rs:949). -/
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

/-! ## The shared hub: a name collision stays in its mount

Every host publishes through a hub (`crates/mcp/src/shared.rs`) and mounts the
registries that follow it: its own, on the daemon every conversation's, and
each child agent's (`Inheritance::mount_for_agent`, mcp/src/shared.rs:403-415, from
`child_tools`, crates/agents/src/lib.rs:2013-2016).
`Source::set` (mcp/src/shared.rs:282-300) stores the new catalog in the hub and has
every mount follow it (`publish_all`, mcp/src/shared.rs:347-372). A registry in which
another source owns one of the names the mount brings refuses them all;
`Mounted::follow` (mcp/src/shared.rs:76-114) then empties the server's source in that
registry, records the mount's diagnostic and answers `Ok`. `set` itself fails
only before it has stored anything: for a catalog with one name twice
(mcp/src/shared.rs:283-288) and for a closed source (mcp/src/shared.rs:296).

A child agent's mount differs from a conversation's in the tools a publication
carries into it: the child's selection only, with the executors wrapped for the
child (`publish`, mcp/src/shared.rs:142-149). What `follow` does with them is the
same, so the model does not tell the two apart. A child's registry has MCP
tools through its mount only: deriving its catalog skips every binding of an
MCP origin (`Inheritance::publishes`, mcp/src/shared.rs:399-401, asked at
crates/agents/src/lib.rs:1954-1959). That skip is not modelled. With it,
`held_catalog_is_current` says of a child's registry too that the MCP tools it
has are bound to the entry's connection, not to an earlier one (#104).

#99 was `set` answering with the first mount's refusal after the hub and the
other mounts had taken the catalog, on which the reconciler revoked the
connection those tools were bound to. Proved here: no registry holds anything
but the hub's current catalog (`held_catalog_is_current`), no mount decides
whether a publication succeeds or a connection is revoked
(`mounts_do_not_steer_the_server`), and the registry that lacks the catalog is
the one that refused it and has its diagnostic (`publication_is_per_registry`,
`mount_follows_or_has_diagnostic`).

`hub` below is `published` above and `conn` the entry's connection: the
reconciler's steps are those of the first model without generations, retries
and cleanups. A step is one iteration of the reconciler, as there. Inside one,
a registry read from another thread can hold a catalog whose connection is not
yet the entry's (between `Source::set` and the assignment in `finish`,
mcp/src/lib.rs:1338-1400) or no longer is (between the revocation and the empty
set in `unhealthy_generation`, mcp/src/lib.rs:1566-1570): the theorems are about the
states between iterations.

Assumption `A-own`: only the hub closes a mount's sources. The `Definitions` in
`Mounted.sources` are never cloned out of it (mcp/src/shared.rs:150-159, 163-167,
338-343) and core removes a source only through its handle
(core/src/tool.rs:2509-2518), so `Gone::Source` (mcp/src/shared.rs:112, 362-364) does not
arise. `Gone::Registry` is `Step.unmount`.

The code's own tests of this: mcp/src/lib.rs:1899-1959, 1965-2022, 2028-2146, and
for a child agent's mount mcp/src/shared.rs:480-573 and
mcp/src/child_agent_tests.rs:201-384, 388-472.
-/

namespace Mounts

/-- Proof-side: one publication of a catalog, named by the connection its tools
are bound to and by the number of the `Source::set` that stored it. Two
catalogs of one connection differ in `ver`. A mount that keeps a selection of
its tools or wraps them for a child agent leaves them bound to that
connection: the wrappers fork, the server's executor is shared
(mcp/src/output.rs:32-39, secrets/src/wrapper.rs:41-52). -/
structure Cat where
  conn : Nat
  ver : Nat

/-- `Rejection` (`mcp/src/shared.rs:64-69`): why one mount keeps the server out
of its registry. -/
structure Rejection where
  /-- The name `DuplicateName` carries. `message` is made of it and of the
  server's name (mcp/src/shared.rs:93-96), so two rejections of one server say the same
  exactly when they have one name. -/
  name : Nat
  /-- `reported`: the mount's conversation has been told. -/
  reported : Bool

/-- `Mounted` (`mcp/src/shared.rs:41-53`) as far as one server goes, with the
part of its registry that decides a publication. Whose registry it is, a
conversation's or a child agent's (`agent`, `keep`, mcp/src/shared.rs:44-48), is not
in the model. -/
structure Mount where
  /-- The publication the registry holds for the server, through `sources`
  (mcp/src/shared.rs:49): its tools as this mount publishes them, which for a child
  agent is the child's selection of them, wrapped for the child
  (mcp/src/shared.rs:136-149). `none` is no source or the empty set. -/
  held : Option Cat
  /-- `rejections` for the server's source (mcp/src/shared.rs:50-52). -/
  rejection : Option Rejection
  /-- Another source of the registry owns a name this mount would bring with
  the server's next catalog: the name `register_set` / `set` answer
  `DuplicateName` with (core/src/tool.rs:2857-2872). The registry's state, not the
  hub's. -/
  taken : Option Nat

/-- One server's source in the hub (`Inner`, `mcp/src/shared.rs:23-32`), the
registries mounted on it, and the reconciler's entry for the server. -/
structure State where
  /-- `entry.connection` (mcp/src/lib.rs:427). -/
  conn : Option Nat
  /-- `Connection::revoke` ran. -/
  fenced : Nat → Bool
  /-- Next unused connection number (model-only). -/
  nextConn : Nat
  /-- Number of the next publication (model-only). -/
  nextVer : Nat
  /-- `Published.tools` in the hub (mcp/src/shared.rs:35-39): what a registry mounted
  later is given. `none` is the empty set, or no source. -/
  hub : Option Cat
  /-- `mounts` (mcp/src/shared.rs:31) by registry; `none` is a registry that is not
  mounted. -/
  mounts : Nat → Option Mount

/-- The entry `follow` leaves in `rejections` for a refusal on `name`
(`mcp/src/shared.rs:93-108`): the one already there when it says the same, so
that what was told is not told again, and otherwise a new, untold one. -/
def record (old : Option Rejection) (name : Nat) : Rejection :=
  match old with
  | some r => if r.name = name then r else ⟨name, false⟩
  | none => ⟨name, false⟩

/-- `Mounted::follow` (`mcp/src/shared.rs:76-114`) over `publish`
(`mcp/src/shared.rs:130-161`), for what the hub holds.

* The empty set has no name to refuse: the registry holds nothing of the
  server and the diagnostic goes.
* A catalog the registry accepts: it holds that catalog and the diagnostic
  goes (mcp/src/shared.rs:83-86).
* A catalog the registry refuses: its source for the server is emptied, so it
  does not keep the previous catalog either (mcp/src/shared.rs:88-92), and the
  diagnostic is recorded. The answer is `Ok` (mcp/src/shared.rs:109). -/
def follow (hub : Option Cat) (mt : Mount) : Mount :=
  match hub, mt.taken with
  | none, _ => { mt with held := none, rejection := none }
  | some k, none => { mt with held := some k, rejection := none }
  | some _, some n => { mt with held := none, rejection := some (record mt.rejection n) }

/-- `publish_all` with `rejected_only = false` (`mcp/src/shared.rs:347-372`): every mount follows. -/
def followAll (hub : Option Cat) (mounts : Nat → Option Mount) : Nat → Option Mount :=
  fun m => (mounts m).map (follow hub)

/-- `Source::retry_rejected` calls `publish_all` with `rejected_only = true`
(`mcp/src/shared.rs:302-315, 347-359`): only mounts with a recorded collision follow. -/
def retryRejected (s : State) : State :=
  { s with mounts := fun m => (s.mounts m).map fun mt =>
      if mt.rejection.isSome then follow s.hub mt else mt }

/-- The hub's entry points (`Hub::mount`, `Hub::mount_with`, `Source::set`,
`Source::retry_rejected`, `Source::set_exposure`, `Source::close`: `mcp/src/shared.rs:215-344`) as the
conversations, the agents and the reconciler call them, and what the other
sources of a registry do. -/
inductive Step : State → State → Prop where
  /-- `Hub::mount` (mcp/src/shared.rs:215-225) for a conversation's registry and
  `Inheritance::mount_for_agent` (mcp/src/shared.rs:403-415) for a child agent's, both
  through `mount_with` (mcp/src/shared.rs:230-268): the registry is mounted and follows
  what the hub holds. The outcome is not looked at (mcp/src/shared.rs:247-251). A
  child's registry is mounted after its own tools are in it
  (crates/agents/src/lib.rs:2009-2016), so `taken` may be one of their names. -/
  | mount {s : State} (m : Nat) (taken : Option Nat) (h : s.mounts m = none) :
      Step s { s with mounts := upd s.mounts m (some (follow s.hub ⟨none, none, taken⟩)) }
  /-- `Mount::drop` (mcp/src/shared.rs:418-425), when the conversation closes or the
  child agent's slot goes (`_mounts`, crates/agents/src/lib.rs:737-738), or
  `publish_all` finding the registry dropped (mcp/src/shared.rs:361, 367-371). -/
  | unmount {s : State} (m : Nat) : Step s { s with mounts := upd s.mounts m none }
  /-- Another source of registry `m` takes a name of the server's next catalog,
  or gives it up. The model lets this happen at any time. A registry in fact
  gives no source a name another of its sources holds (core/src/tool.rs:2857-2872),
  so it cannot come to refuse the very catalog it holds; the theorems are
  about the larger set of runs. -/
  | retake {s : State} {mt : Mount} (m : Nat) (taken : Option Nat) (h : s.mounts m = some mt) :
      Step s { s with mounts := upd s.mounts m (some { mt with taken := taken }) }
  /-- The agent whose registry mount `m` serves reaches a model step: the
  mount's refresher (mcp/src/shared.rs:437-448) hands over the diagnostic it has not
  been told and marks it (`unreported`, mcp/src/shared.rs:117-126). -/
  | notice {s : State} {mt : Mount} {r : Rejection} (m : Nat) (h : s.mounts m = some mt)
      (hr : mt.rejection = some r) (hu : r.reported = false) :
      Step s { s with
        mounts := upd s.mounts m (some { mt with rejection := some { r with reported := true } }) }
  /-- A setup returns a connection and `Source::set` stores its catalog
  (mcp/src/lib.rs:1338-1415, mcp/src/shared.rs:296-299). No mount is asked. The entry has
  no connection while its setup is in flight (`setup_in_flight` above). -/
  | publish {s : State} (hn : s.conn = none) :
      Step s { s with
        conn := some s.nextConn, nextConn := s.nextConn + 1, nextVer := s.nextVer + 1
        hub := some ⟨s.nextConn, s.nextVer⟩
        mounts := followAll (some ⟨s.nextConn, s.nextVer⟩) s.mounts }
  /-- A setup returns a connection that is not published and is revoked: it
  belongs to an obsolete generation (mcp/src/lib.rs:1295-1304), its fence was already
  closed (mcp/src/lib.rs:1319-1337), or `Source::set` refuses its catalog before storing
  it (mcp/src/lib.rs:1416-1433), for a name it has twice (mcp/src/shared.rs:283-288) or
  because the source is closed (mcp/src/shared.rs:296). -/
  | discard {s : State} :
      Step s { s with nextConn := s.nextConn + 1, fenced := upd s.fenced s.nextConn true }
  /-- A replacement catalog of the entry's connection is stored under its fence
  (`publish_catalog`, mcp/src/lib.rs:1470-1518). -/
  | catalog {s : State} {c : Nat} (h : s.conn = some c) (hf : s.fenced c = false) :
      Step s { s with
        nextVer := s.nextVer + 1
        hub := some ⟨c, s.nextVer⟩
        mounts := followAll (some ⟨c, s.nextVer⟩) s.mounts }
  /-- An unchanged discovery passes the same connection check and publication fence
  (`mcp/src/lib.rs:774-777, 1487-1496, 1514-1517`) but keeps the hub and version. -/
  | retry {s : State} {c : Nat} (h : s.conn = some c) (hf : s.fenced c = false) :
      Step s (retryRejected s)
  /-- `Source::set_exposure` (mcp/src/shared.rs:317-332, mcp/src/lib.rs:1280): every mount
  follows the catalog the hub already holds. -/
  | exposure {s : State} : Step s { s with mounts := followAll s.hub s.mounts }
  /-- `unhealthy_generation` (mcp/src/lib.rs:1549-1599), also after a refused
  replacement catalog (mcp/src/lib.rs:777-784), or the entry's removal by `reconcile`
  (mcp/src/lib.rs:976-1008) and at shutdown (mcp/src/lib.rs:915-930): the connection is
  revoked, and the empty set is published (mcp/src/lib.rs:1570) or the source closed
  (`Source::close`, mcp/src/shared.rs:335-344). Either way no registry holds anything
  of the server and no diagnostic about it is left. -/
  | withdraw {s : State} {c : Nat} (h : s.conn = some c) :
      Step s { s with
        conn := none, fenced := upd s.fenced c true
        hub := none, mounts := followAll none s.mounts }
  /-- The same for an entry without a connection. -/
  | withdrawIdle {s : State} (h : s.conn = none) :
      Step s { s with hub := none, mounts := followAll none s.mounts }
  /-- A connection fences itself (mcp/src/stdio.rs:222-247, 498, 269). -/
  | selfFence {s : State} (c : Nat) (h : c < s.nextConn) :
      Step s { s with fenced := upd s.fenced c true }

/-- `Hub::new` (`mcp/src/shared.rs:171-182`): no source, no mount. -/
def init : State where
  conn := none
  fenced := fun _ => false
  nextConn := 0
  nextVer := 0
  hub := none
  mounts := fun _ => none

/-- Proof-side: states reachable from `init`. -/
inductive Reachable : State → Prop where
  | init : Reachable init
  | step {s s' : State} : Reachable s → Step s s' → Reachable s'

/-- Proof-side: a mount agrees with the hub. It holds the hub's catalog and has
no diagnostic, or the hub has a catalog of which it holds nothing and it has
one. -/
def Agrees (hub : Option Cat) (mt : Mount) : Prop :=
  (mt.held = hub ∧ mt.rejection = none) ∨
    (mt.held = none ∧ (∃ k, hub = some k) ∧ ∃ r, mt.rejection = some r)

/-- Proof-side: the inductive invariant. -/
structure Inv (s : State) : Prop where
  /-- The hub's catalog is bound to the entry's connection, and its number is
  spent. -/
  hub_cur : ∀ k, s.hub = some k → s.conn = some k.conn ∧ k.ver < s.nextVer
  agrees : ∀ m mt, s.mounts m = some mt → Agrees s.hub mt

theorem record_name (old : Option Rejection) (n : Nat) : (record old n).name = n := by
  cases old with
  | none => rfl
  | some r =>
    by_cases h : r.name = n
    · simp [record, h]
    · simp [record, h]

theorem record_same {r : Rejection} {n : Nat} (h : r.name = n) : record (some r) n = r := by
  simp [record, h]

theorem record_other {r : Rejection} {n : Nat} (h : r.name ≠ n) :
    record (some r) n = ⟨n, false⟩ := by
  simp [record, h]

theorem follow_agrees (hub : Option Cat) (mt : Mount) : Agrees hub (follow hub mt) := by
  cases mt with
  | mk held rejection taken =>
    cases taken with
    | none =>
      cases hub with
      | none => exact Or.inl ⟨rfl, rfl⟩
      | some k => exact Or.inl ⟨rfl, rfl⟩
    | some n =>
      cases hub with
      | none => exact Or.inl ⟨rfl, rfl⟩
      | some k => exact Or.inr ⟨rfl, ⟨k, rfl⟩, ⟨_, rfl⟩⟩

theorem follow_free (k : Cat) {mt : Mount} (h : mt.taken = none) :
    (follow (some k) mt).held = some k ∧ (follow (some k) mt).rejection = none := by
  cases mt with
  | mk held rejection taken =>
    have h' : taken = none := h
    subst h'
    exact ⟨rfl, rfl⟩

theorem follow_taken (k : Cat) {mt : Mount} {n : Nat} (h : mt.taken = some n) :
    (follow (some k) mt).held = none ∧
      (follow (some k) mt).rejection = some (record mt.rejection n) := by
  cases mt with
  | mk held rejection taken =>
    have h' : taken = some n := h
    subst h'
    exact ⟨rfl, rfl⟩

/-- `follow` re-arms a diagnostic only for another name. -/
theorem follow_keeps_told (hub : Option Cat) {mt : Mount} {r r' : Rejection}
    (hr : mt.rejection = some r) (hr' : (follow hub mt).rejection = some r')
    (hn : r'.name = r.name) (ht : r.reported = true) : r'.reported = true := by
  cases mt with
  | mk held rejection taken =>
    have hr0 : rejection = some r := hr
    subst hr0
    cases taken with
    | none =>
      cases hub with
      | none => have h2 : (none : Option Rejection) = some r' := hr'; cases h2
      | some k => have h2 : (none : Option Rejection) = some r' := hr'; cases h2
    | some n =>
      cases hub with
      | none => have h2 : (none : Option Rejection) = some r' := hr'; cases h2
      | some k =>
        have h2 : some (record (some r) n) = some r' := hr'
        cases h2
        by_cases hrn : r.name = n
        · rw [record_same hrn]; exact ht
        · rw [record_other hrn] at hn
          exact absurd hn.symm hrn

theorem followAll_some {hub : Option Cat} {mounts : Nat → Option Mount} {m : Nat} {mt : Mount}
    (hm : mounts m = some mt) : followAll hub mounts m = some (follow hub mt) := by
  simp [followAll, hm]

theorem followAll_inv {hub : Option Cat} {mounts : Nat → Option Mount} {m : Nat} {mt' : Mount}
    (hm' : followAll hub mounts m = some mt') : ∃ mt, mounts m = some mt ∧ mt' = follow hub mt := by
  cases hm : mounts m with
  | none => simp [followAll, hm] at hm'
  | some mt =>
    rw [followAll_some hm] at hm'
    cases hm'
    exact ⟨mt, rfl, rfl⟩

theorem followAll_at {hub : Option Cat} {mounts : Nat → Option Mount} {m : Nat} {mt mt' : Mount}
    (hm : mounts m = some mt) (hm' : followAll hub mounts m = some mt') : mt' = follow hub mt := by
  rw [followAll_some hm] at hm'
  cases hm'
  rfl

theorem upd_at {mounts : Nat → Option Mount} {m0 m : Nat} {v : Option Mount} {mt' : Mount}
    (hm' : upd mounts m0 v m = some mt') :
    (m = m0 ∧ v = some mt') ∨ (m ≠ m0 ∧ mounts m = some mt') := by
  by_cases hmm : m = m0
  · subst hmm
    rw [upd_same] at hm'
    exact Or.inl ⟨rfl, hm'⟩
  · rw [upd_other _ _ _ _ hmm] at hm'
    exact Or.inr ⟨hmm, hm'⟩

theorem agrees_upd {hub : Option Cat} {mounts : Nat → Option Mount} (m : Nat) {v : Option Mount}
    (h : ∀ m' mt, mounts m' = some mt → Agrees hub mt) (hv : ∀ mt, v = some mt → Agrees hub mt) :
    ∀ m' mt, upd mounts m v m' = some mt → Agrees hub mt := by
  intro m' mt hm
  rcases upd_at hm with ⟨_, h1⟩ | ⟨_, h1⟩
  · exact hv mt h1
  · exact h m' mt h1

theorem agrees_followAll (hub : Option Cat) (mounts : Nat → Option Mount) :
    ∀ m mt, followAll hub mounts m = some mt → Agrees hub mt := by
  intro m mt hm
  obtain ⟨mt0, _, rfl⟩ := followAll_inv hm
  exact follow_agrees hub mt0

theorem inv_init : Inv init :=
  ⟨fun k hk => (by cases hk), fun m mt hm => (by cases hm)⟩

theorem inv_step {s s' : State} (hi : Inv s) (hs : Step s s') : Inv s' := by
  cases hs with
  | mount m taken h =>
    refine ⟨hi.hub_cur, agrees_upd m hi.agrees ?_⟩
    intro mt hv
    cases hv
    exact follow_agrees _ _
  | unmount m => exact ⟨hi.hub_cur, agrees_upd m hi.agrees (fun mt hv => by cases hv)⟩
  | @retake mt m taken h =>
    refine ⟨hi.hub_cur, agrees_upd m hi.agrees ?_⟩
    intro mt' hv
    cases hv
    exact hi.agrees m mt h
  | @notice mt r m h hr hu =>
    refine ⟨hi.hub_cur, agrees_upd m hi.agrees ?_⟩
    intro mt' hv
    cases hv
    rcases hi.agrees m mt h with ⟨_, hnone⟩ | ⟨hheld, hk, _⟩
    · rw [hr] at hnone; cases hnone
    · exact Or.inr ⟨hheld, hk, ⟨_, rfl⟩⟩
  | publish hn =>
    refine ⟨?_, agrees_followAll _ _⟩
    intro k hk
    have hk' : some (⟨s.nextConn, s.nextVer⟩ : Cat) = some k := hk
    cases hk'
    exact ⟨rfl, Nat.lt_succ_self _⟩
  | discard => exact ⟨hi.hub_cur, hi.agrees⟩
  | @catalog c h hf =>
    refine ⟨?_, agrees_followAll _ _⟩
    intro k hk
    have hk' : some (⟨c, s.nextVer⟩ : Cat) = some k := hk
    cases hk'
    exact ⟨h, Nat.lt_succ_self _⟩
  | retry h hf =>
    refine ⟨hi.hub_cur, ?_⟩
    intro m mt hm
    cases h0 : s.mounts m with
    | none => simp [retryRejected, h0] at hm
    | some old =>
      simp only [retryRejected, h0, Option.map_some, Option.some.injEq] at hm
      subst mt
      split
      · exact follow_agrees _ _
      · exact hi.agrees m old h0
  | exposure => exact ⟨hi.hub_cur, agrees_followAll _ _⟩
  | withdraw h => exact ⟨fun k hk => (by cases hk), agrees_followAll _ _⟩
  | withdrawIdle h => exact ⟨fun k hk => (by cases hk), agrees_followAll _ _⟩
  | selfFence c h => exact ⟨hi.hub_cur, hi.agrees⟩

theorem inv_of_reachable {s : State} (h : Reachable s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact inv_step ih hs

/-- **The hub's catalog is bound to the entry's connection**, and its number is
spent: what a later `Source::set` stores is another catalog. -/
theorem hub_catalog_is_current {s : State} (h : Reachable s) {k : Cat} (hk : s.hub = some k) :
    s.conn = some k.conn ∧ k.ver < s.nextVer :=
  (inv_of_reachable h).hub_cur k hk

/-- **A registry holds the hub's current catalog or nothing.** Whatever a
mounted registry holds for the server, a conversation's or a child agent's, is
the catalog the hub holds now, not an earlier one, and its tools are bound to
the entry's connection: so `published_is_current` holds in every mount. The
state of #99, a registry or the hub holding the catalog of a connection the
entry no longer has, is unreachable. -/
theorem held_catalog_is_current {s : State} (h : Reachable s) {m : Nat} {mt : Mount} {k : Cat}
    (hm : s.mounts m = some mt) (hk : mt.held = some k) :
    s.hub = some k ∧ s.conn = some k.conn := by
  have hi := inv_of_reachable h
  rcases hi.agrees m mt hm with ⟨hh, _⟩ | ⟨hn, _, _⟩
  · have hhub : s.hub = some k := by rw [← hh]; exact hk
    exact ⟨hhub, (hi.hub_cur k hhub).1⟩
  · rw [hn] at hk; cases hk

/-- **A registry that lacks the hub's catalog has its diagnostic, and only
then.** A mounted registry holds exactly what the hub holds and has no
diagnostic, or it holds nothing of a catalog the hub has and has one. -/
theorem mount_follows_or_has_diagnostic {s : State} (h : Reachable s) {m : Nat} {mt : Mount}
    (hm : s.mounts m = some mt) :
    (mt.held = s.hub ∧ mt.rejection = none) ∨
      (mt.held = none ∧ (∃ k, s.hub = some k) ∧ ∃ r, mt.rejection = some r) :=
  (inv_of_reachable h).agrees m mt hm

/-- **A publication is decided registry by registry.** When a step puts a new
catalog in the hub, every mounted registry in which no other source owns one
of its names holds that catalog afterwards and has no diagnostic, whatever the
other registries do; every mounted registry in which one does holds nothing,
not the previous catalog either, and has the diagnostic that names the
collision, untold if it had none before. So a registry is retried at every
publication. -/
theorem publication_is_per_registry {s s' : State} (hs : Step s s') {k : Cat}
    (hk : s'.hub = some k) (hne : s.hub ≠ some k) {m : Nat} {mt : Mount}
    (hm : s.mounts m = some mt) :
    ∃ mt', s'.mounts m = some mt' ∧
      (mt.taken = none → mt'.held = some k ∧ mt'.rejection = none) ∧
      (∀ n, mt.taken = some n → mt'.held = none ∧
        ∃ r, mt'.rejection = some r ∧ r.name = n ∧ (mt.rejection = none → r.reported = false)) := by
  have fresh : ∀ k' : Cat, k' = k →
      ∃ mt', followAll (some k') s.mounts m = some mt' ∧
        (mt.taken = none → mt'.held = some k ∧ mt'.rejection = none) ∧
        (∀ n, mt.taken = some n →
          mt'.held = none ∧
            ∃ r, mt'.rejection = some r ∧ r.name = n ∧
              (mt.rejection = none → r.reported = false)) := by
    intro k' hk'
    subst hk'
    refine ⟨_, followAll_some hm, follow_free _, ?_⟩
    intro n hn
    exact ⟨(follow_taken _ hn).1, _, (follow_taken _ hn).2, record_name _ _,
      fun h => (by simp [h, record])⟩
  cases hs with
  | mount m' taken h => exact absurd hk hne
  | unmount m' => exact absurd hk hne
  | retake m' taken h => exact absurd hk hne
  | notice m' h hr hu => exact absurd hk hne
  | publish hn =>
    have hk' : some (⟨s.nextConn, s.nextVer⟩ : Cat) = some k := hk
    exact fresh _ (Option.some.inj hk')
  | discard => exact absurd hk hne
  | @catalog c h hf =>
    have hk' : some (⟨c, s.nextVer⟩ : Cat) = some k := hk
    exact fresh _ (Option.some.inj hk')
  | retry h hf => exact absurd hk hne
  | exposure => exact absurd hk hne
  | withdraw h => have hk' : (none : Option Cat) = some k := hk; cases hk'
  | withdrawIdle h => have hk' : (none : Option Cat) = some k := hk; cases hk'
  | selfFence c h => exact absurd hk hne

/-- **A diagnostic is told once.** `notice` hands over only a diagnostic that
has not been told, and marks it. No step makes a told diagnostic untold while
it names the same collision: the next refusal on that name keeps the mark
(mcp/src/shared.rs:97-98). To be told again the registry must have taken a catalog
in between, the server must have gone, or the name must be another. -/
theorem told_diagnostic_is_not_repeated {s s' : State} (hs : Step s s') {m : Nat}
    {mt mt' : Mount} {r r' : Rejection} (hm : s.mounts m = some mt)
    (hm' : s'.mounts m = some mt') (hr : mt.rejection = some r)
    (hr' : mt'.rejection = some r') (hn : r'.name = r.name) (ht : r.reported = true) :
    r'.reported = true := by
  have same : s.mounts m = some mt' → r'.reported = true := by
    intro h
    rw [hm] at h
    cases h
    rw [hr] at hr'
    cases hr'
    exact ht
  have followed : ∀ hub, followAll hub s.mounts m = some mt' → r'.reported = true := by
    intro hub h
    have := followAll_at hm h
    subst this
    exact follow_keeps_told hub hr hr' hn ht
  cases hs with
  | mount m0 taken h =>
    rcases upd_at hm' with ⟨rfl, _⟩ | ⟨_, h1⟩
    · rw [hm] at h; cases h
    · exact same h1
  | unmount m0 =>
    rcases upd_at hm' with ⟨_, h1⟩ | ⟨_, h1⟩
    · cases h1
    · exact same h1
  | @retake mt0 m0 taken h =>
    rcases upd_at hm' with ⟨rfl, h1⟩ | ⟨_, h1⟩
    · have e1 : mt0 = mt := Option.some.inj (h.symm.trans hm)
      have e2 : mt'.rejection = mt.rejection := by rw [← Option.some.inj h1, e1]
      rw [e2, hr] at hr'
      cases hr'
      exact ht
    · exact same h1
  | @notice mt0 r0 m0 h hr0 hu =>
    rcases upd_at hm' with ⟨rfl, h1⟩ | ⟨_, h1⟩
    · cases h1
      have hr'' : some ({ r0 with reported := true } : Rejection) = some r' := hr'
      cases hr''
      rfl
    · exact same h1
  | publish hn' => exact followed _ hm'
  | discard => exact same hm'
  | catalog h hf => exact followed _ hm'
  | retry h hf =>
    apply followed s.hub
    simpa [retryRejected, followAll, hm, hr] using hm'
  | exposure => exact followed _ hm'
  | withdraw h => exact followed _ hm'
  | withdrawIdle h => exact followed _ hm'
  | selfFence c h => exact same hm'

/-- **Where "told once" ends: a withdrawal clears the record.** Registry 0
refuses the server's catalog on name 7 and has been told. The server is
withdrawn and publishes again, which is what a reconnect does: the record went
with the withdrawal (mcp/src/shared.rs:83-86), so the refusal on the same name is a
new, untold diagnostic (mcp/src/shared.rs:97-106) and `notice` hands it over again. -/
theorem diagnostic_is_told_again_after_reconnect :
    ∃ s₁ s₂ s₃, Reachable s₁ ∧ Step s₁ s₂ ∧ Step s₂ s₃ ∧
      s₁.mounts 0 = some ⟨none, some ⟨7, true⟩, some 7⟩ ∧
      s₃.mounts 0 = some ⟨none, some ⟨7, false⟩, some 7⟩ := by
  have r0 : Reachable init := Reachable.init
  have r1 := Reachable.step r0 (Step.mount (s := init) 0 (some 7) rfl)
  have r2 := Reachable.step r1 (Step.publish rfl)
  have r3 := Reachable.step r2
    (Step.notice (mt := ⟨none, some ⟨7, false⟩, some 7⟩) (r := ⟨7, false⟩) 0 rfl rfl rfl)
  exact ⟨_, _, _, r3, Step.withdraw (c := 0) rfl, Step.publish rfl, rfl, rfl⟩

/-- **The mounts do not steer the server.** Put any mounts in place of a
state's: it still takes every step the state takes, to the same connection,
fences and hub (a step that only touches a mount it need not take). So no
registry, whatever names it owns and whenever it was mounted, makes a
publication fail, revokes a connection or changes what the hub gives the
others (#99). -/
theorem mounts_do_not_steer_the_server {s s' : State} (hs : Step s s')
    (other : Nat → Option Mount) :
    ∃ other', { s with mounts := other } = { s' with mounts := other' } ∨
      Step { s with mounts := other } { s' with mounts := other' } := by
  cases hs with
  | mount m taken h => exact ⟨other, Or.inl rfl⟩
  | unmount m => exact ⟨other, Or.inl rfl⟩
  | retake m taken h => exact ⟨other, Or.inl rfl⟩
  | notice m h hr hu => exact ⟨other, Or.inl rfl⟩
  | publish hn => exact ⟨_, Or.inr (Step.publish (s := { s with mounts := other }) hn)⟩
  | discard => exact ⟨other, Or.inr (Step.discard (s := { s with mounts := other }))⟩
  | catalog h hf => exact ⟨_, Or.inr (Step.catalog (s := { s with mounts := other }) h hf)⟩
  | retry h hf => exact ⟨other, Or.inl rfl⟩
  | exposure => exact ⟨_, Or.inr (Step.exposure (s := { s with mounts := other }))⟩
  | withdraw h => exact ⟨_, Or.inr (Step.withdraw (s := { s with mounts := other }) h)⟩
  | withdrawIdle h => exact ⟨_, Or.inr (Step.withdrawIdle (s := { s with mounts := other }) h)⟩
  | selfFence c h => exact ⟨other, Or.inr (Step.selfFence (s := { s with mounts := other }) c h)⟩

/-- **An unchanged discovery repairs a cleared collision.** On the live connection
it restores the rejected mount without a new catalog version or a change to any
mount that was not rejected. -/
theorem retry_restores_cleared_collision {s : State} {k : Cat} {m : Nat} {mt : Mount}
    {r : Rejection} (hk : s.hub = some k) (hc : s.conn = some k.conn)
    (hf : s.fenced k.conn = false) (hm : s.mounts m = some mt)
    (hr : mt.rejection = some r) (ht : mt.taken = none) :
    Step s (retryRejected s) ∧ (retryRejected s).hub = some k ∧
      (retryRejected s).nextVer = s.nextVer ∧
      (retryRejected s).mounts m = some { mt with held := some k, rejection := none } ∧
      ∀ n other, s.mounts n = some other → other.rejection = none →
        (retryRejected s).mounts n = some other := by
  refine ⟨Step.retry hc hf, hk, rfl, ?_, ?_⟩
  · simp [retryRejected, hm, hr, hk, follow, ht]
  · intro n other ho hn
    simp [retryRejected, ho, hn]

/-- **A collision stays local** (the trace of #99). Registry 0 and registry 1
are mounted, another source of registry 1 owns name 7 of the server's catalog,
and a setup publishes that catalog: the entry keeps the connection, unrevoked,
the hub and registry 0 hold the catalog, and registry 1 holds nothing and has
its diagnostic, not yet told. -/
theorem collision_stays_local :
    ∃ s k, Reachable s ∧ s.hub = some k ∧ s.conn = some k.conn ∧ s.fenced k.conn = false ∧
      s.mounts 0 = some ⟨some k, none, none⟩ ∧
      s.mounts 1 = some ⟨none, some ⟨7, false⟩, some 7⟩ := by
  have r0 : Reachable init := Reachable.init
  have r1 := Reachable.step r0 (Step.mount (s := init) 0 none rfl)
  have r2 := Reachable.step r1 (Step.mount 1 (some 7) rfl)
  have r3 := Reachable.step r2 (Step.publish rfl)
  exact ⟨_, ⟨0, 0⟩, r3, rfl, rfl, rfl, rfl, rfl⟩

end Mounts

/-! ## The boundary of "a revoked server serves no call"

`StdioConnection::call` (mcp/src/stdio.rs:450-507) checks `closed`, then hands the
request to the SDK peer; `revoke` (mcp/src/stdio.rs:530-551) sets `closed`. The check and
the hand-over are two steps.
-/

namespace Call

/-- One stdio connection as its callers see it (`mcp/src/stdio.rs:420-431`). -/
structure State where
  /-- `StdioConnection.closed` (mcp/src/stdio.rs:421, 532). -/
  closed : Bool
  /-- Calls past the check at mcp/src/stdio.rs:465 that have not reached mcp/src/stdio.rs:475. -/
  admitted : Nat
  /-- Ghost: `admitted` at the moment of the first `revoke`. -/
  atRevoke : Nat
  /-- Ghost: requests handed to the peer while `closed` was set. -/
  sentAfter : Nat

/-- The steps of `StdioConnection::call` (`mcp/src/stdio.rs:450-507`) and of
`revoke` (`mcp/src/stdio.rs:530-551`). -/
inductive Step : State → State → Prop where
  /-- The check passes (mcp/src/stdio.rs:451-467). -/
  | admit {s : State} (h : s.closed = false) : Step s { s with admitted := s.admitted + 1 }
  /-- The request is handed to the peer (mcp/src/stdio.rs:471-476). -/
  | send {s : State} (h : 0 < s.admitted) :
      Step s { s with
        admitted := s.admitted - 1
        sentAfter := s.sentAfter + (if s.closed = true then 1 else 0) }
  /-- `Connection::revoke` (mcp/src/stdio.rs:530-551). -/
  | revoke {s : State} :
      Step s { s with closed := true, atRevoke := if s.closed = true then s.atRevoke else s.admitted }

/-- A connection as `connect` returns it (`mcp/src/stdio.rs:180-191`): open, no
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

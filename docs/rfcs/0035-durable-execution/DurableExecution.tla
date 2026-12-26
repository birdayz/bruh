---------------------------- MODULE DurableExecution ----------------------------
(***************************************************************************)
(* Durable execution of bruh sessions (RFC 0035).                          *)
(*                                                                         *)
(* Each agent's state is a fold over its journal. Every transition is a    *)
(* durable journal write made BEFORE the effect it authorises (write       *)
(* ahead); executors hold per-agent leases that die with their process;    *)
(* any executor drives any agent that still needs work. Starting, resuming *)
(* and adopting are the same rule.                                         *)
(*                                                                         *)
(* The model: a root agent and one child. A human types into the root. The *)
(* root's first step schedules three calls: an effectful in-process tool   *)
(* (r1), a detached supervised process (r2, e.g. local bash) and           *)
(* a request to the child (ask). The child's first step schedules a        *)
(* read-only tool (k1) and an idempotent keyed tool (k2). Executors (the   *)
(* daemon and/or an in-process TUI) may exit at any point: crash, SIGKILL, *)
(* quit or upgrade all look the same to the journal.                       *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Executors,      \* e.g. {"daemon", "tui"}, or {"tui"} with no daemon
    MaxAttempts,    \* resumes without progress before a turn is failed
    MaxExits        \* executor exits explored (crash, kill, quit, upgrade)

Nobody   == "nobody"
Agents   == {"root", "child"}
Calls    == {"r1", "r2", "ask", "k1", "k2"}
Human    == {"h1", "h2"}
Msgs     == Human \cup {"req", "rep"}

CallsOf(a) == IF a = "root" THEN {"r1", "r2", "ask"} ELSE {"k1", "k2"}
AgentOf(c) == IF c \in CallsOf("root") THEN "root" ELSE "child"
Kind == [r1 |-> "Effectful", r2 |-> "Detached", ask |-> "Ask",
         k1 |-> "ReadOnly",  k2 |-> "Idempotent"]
InProcess == {"ReadOnly", "Idempotent", "Effectful"}
From(m) == IF m = "req" THEN "root" ELSE "child"
To(m)   == IF m = "req" THEN "child" ELSE "root"

Phases   == {"Idle", "Ready", "Sampling", "Calls", "Ended"}
Working  == {"Ready", "Sampling", "Calls"}
Outcomes == {"none", "Done", "Stopped", "Failed"}

VARIABLES
    \* ---- durable: the fold of each agent's journal --------------------
    phase,      \* [Agents -> Phases]
    outcome,    \* [Agents -> Outcomes]   how the last turn ended
    issued,     \* [Agents -> BOOLEAN]    the step that schedules calls happened
    call,       \* [Calls -> {"none","scheduled","started","done"}]
    result,     \* [Calls -> {"none","ok","lost","cancelled"}]
    queued,     \* [Agents -> SUBSET Msgs] durable inbox, keyed by message id
    accepted,   \* [Agents -> SUBSET Msgs] inputs accepted into history
    outbox,     \* [Agents -> SUBSET Msgs] messages this agent committed to send
    acked,      \* SUBSET Msgs             sends confirmed in the recipient inbox
    attempts,   \* [Agents -> Nat]         resumes since the last progress
    \* ---- volatile: dies with its executor ------------------------------
    alive,      \* [Executors -> BOOLEAN]
    owner,      \* [Agents -> Executors \cup {Nobody}]  lease (flock)
    running,    \* [Calls -> BOOLEAN]      in-process tool executing
    effected,   \* [Calls -> BOOLEAN]      in-process tool finished, result in memory
    \* ---- the outside world ---------------------------------------------
    proc,       \* [Calls -> {"none","running","effected","exited","killed"}] supervised process
    execs,      \* [Calls -> Nat]          real-world effects performed
    keyed,      \* [Calls -> BOOLEAN]      idempotency key already applied
    \* ---- history, for properties only ----------------------------------
    acceptCount,\* [Msgs -> Nat]
    sends,      \* [Msgs -> Nat]
    exits       \* Nat

durable  == <<phase, outcome, issued, call, result, queued, accepted, outbox, acked, attempts>>
volatile == <<alive, owner, running, effected>>
world    == <<proc, execs, keyed>>
history  == <<acceptCount, sends, exits>>
vars     == <<durable, volatile, world, history>>

-----------------------------------------------------------------------------
(* Derived state *)

Owned(e, a)    == alive[e] /\ owner[a] = e
Pending(a)     == queued[a] \ accepted[a]
Undelivered(a) == outbox[a] \ acked
NeedsWork(a)   == phase[a] \in Working \/ Pending(a) # {} \/ Undelivered(a) # {}
\* Waiting is a boundary: every call is answered except requests to agents.
Waiting(a)     == phase[a] = "Calls" /\
                  \A c \in CallsOf(a) : call[c] = "done" \/ (Kind[c] = "Ask" /\ call[c] = "started")
Boundary(a)    == phase[a] \in {"Idle", "Ended", "Ready"} \/ Waiting(a)
Progress(a)    == attempts' = [attempts EXCEPT ![a] = 0]

TypeOK ==
    /\ phase \in [Agents -> Phases]
    /\ outcome \in [Agents -> Outcomes]
    /\ issued \in [Agents -> BOOLEAN]
    /\ call \in [Calls -> {"none", "scheduled", "started", "done"}]
    /\ result \in [Calls -> {"none", "ok", "lost", "cancelled"}]
    /\ queued \in [Agents -> SUBSET Msgs]
    /\ accepted \in [Agents -> SUBSET Msgs]
    /\ outbox \in [Agents -> SUBSET Msgs]
    /\ acked \in SUBSET Msgs
    /\ attempts \in [Agents -> 0..MaxAttempts]
    /\ alive \in [Executors -> BOOLEAN]
    /\ owner \in [Agents -> Executors \cup {Nobody}]
    /\ running \in [Calls -> BOOLEAN]
    /\ effected \in [Calls -> BOOLEAN]
    /\ proc \in [Calls -> {"none", "running", "effected", "exited", "killed"}]
    /\ execs \in [Calls -> Nat]
    /\ keyed \in [Calls -> BOOLEAN]
    /\ acceptCount \in [Msgs -> Nat]
    /\ sends \in [Msgs -> Nat]
    /\ exits \in 0..MaxExits

-----------------------------------------------------------------------------
(* One atomic journal batch ends a turn: open calls are answered          *)
(* "cancelled", their processes are killed, and a child's reply to the    *)
(* request it worked on is committed to its outbox in the same batch.     *)
EndTurn(a, why) ==
    LET open == {c \in CallsOf(a) : call[c] \in {"scheduled", "started"}}
        owes == a = "child" /\ "req" \in accepted[a] /\ "rep" \notin outbox[a]
    IN
    /\ phase'    = [phase EXCEPT ![a] = "Ended"]
    /\ outcome'  = [outcome EXCEPT ![a] = why]
    /\ call'     = [c \in Calls |-> IF c \in open THEN "done" ELSE call[c]]
    /\ result'   = [c \in Calls |-> IF c \in open THEN "cancelled" ELSE result[c]]
    /\ running'  = [c \in Calls |-> IF c \in CallsOf(a) THEN FALSE ELSE running[c]]
    /\ effected' = [c \in Calls |-> IF c \in CallsOf(a) THEN FALSE ELSE effected[c]]
    /\ proc'     = [c \in Calls |-> IF c \in open /\ proc[c] \in {"running", "effected"} THEN "killed" ELSE proc[c]]
    /\ Progress(a)
    /\ outbox'   = IF owes THEN [outbox EXCEPT ![a] = @ \cup {"rep"}] ELSE outbox
    /\ sends'    = IF owes THEN [sends EXCEPT !["rep"] = @ + 1] ELSE sends

EndTurnKeeps == <<issued, queued, accepted, acked, alive, execs, keyed, acceptCount, exits>>

-----------------------------------------------------------------------------
(* Init *)

Init ==
    /\ phase = [a \in Agents |-> "Idle"]
    /\ outcome = [a \in Agents |-> "none"]
    /\ issued = [a \in Agents |-> FALSE]
    /\ call = [c \in Calls |-> "none"]
    /\ result = [c \in Calls |-> "none"]
    /\ queued = [a \in Agents |-> {}]
    /\ accepted = [a \in Agents |-> {}]
    /\ outbox = [a \in Agents |-> {}]
    /\ acked = {}
    /\ attempts = [a \in Agents |-> 0]
    /\ alive = [e \in Executors |-> TRUE]
    /\ owner = [a \in Agents |-> Nobody]
    /\ running = [c \in Calls |-> FALSE]
    /\ effected = [c \in Calls |-> FALSE]
    /\ proc = [c \in Calls |-> "none"]
    /\ execs = [c \in Calls |-> 0]
    /\ keyed = [c \in Calls |-> FALSE]
    /\ acceptCount = [m \in Msgs |-> 0]
    /\ sends = [m \in Msgs |-> 0]
    /\ exits = 0

-----------------------------------------------------------------------------
(* The human *)

\* Typing appends to the root's durable inbox; it needs no lease.
Type(h) ==
    /\ h \notin queued["root"]
    /\ \E e \in Executors : alive[e]
    /\ queued' = [queued EXCEPT !["root"] = @ \cup {h}]
    /\ UNCHANGED <<phase, outcome, issued, call, result, accepted, outbox, acked, attempts>>
    /\ UNCHANGED <<volatile, world, history>>

\* Esc / stop: a terminal outcome, never resumed.
Stop(a) ==
    /\ owner[a] # Nobody /\ alive[owner[a]]
    /\ phase[a] \in Working
    /\ EndTurn(a, "Stopped")
    /\ UNCHANGED <<EndTurnKeeps, owner>>

-----------------------------------------------------------------------------
(* Executors: lease, resume, exit *)

\* The single resume rule: a free agent that needs work is taken by any live
\* executor. Taking a turn that was cut off counts an attempt; too many
\* attempts without progress fail the turn instead of running it again.
Acquire(e, a) ==
    /\ alive[e] /\ owner[a] = Nobody /\ NeedsWork(a)
    /\ owner' = [owner EXCEPT ![a] = e]
    /\ IF phase[a] \in Working
         THEN IF attempts[a] + 1 > MaxAttempts
                THEN EndTurn(a, "Failed") /\ UNCHANGED EndTurnKeeps
                ELSE /\ attempts' = [attempts EXCEPT ![a] = @ + 1]
                     /\ UNCHANGED <<phase, outcome, issued, call, result, queued, accepted, outbox, acked>>
                     /\ UNCHANGED <<alive, running, effected, world, history>>
         ELSE UNCHANGED <<durable, alive, running, effected, world, history>>

\* Crash, SIGKILL, OOM, upgrade or quit: volatile state is lost, leases are
\* released by the kernel, in-process tools die with the process group. The
\* journal survives. A supervised process survives only a graceful hand-off,
\* which only the daemon makes (it suspends detached processes before it
\* exits); any other exit kills it through the reaper.
Exit(e, handoff) ==
    /\ alive[e] /\ exits < MaxExits
    /\ handoff => e = "daemon"
    /\ alive' = [alive EXCEPT ![e] = FALSE]
    /\ owner' = [a \in Agents |-> IF owner[a] = e THEN Nobody ELSE owner[a]]
    /\ running'  = [c \in Calls |-> IF owner[AgentOf(c)] = e THEN FALSE ELSE running[c]]
    /\ effected' = [c \in Calls |-> IF owner[AgentOf(c)] = e THEN FALSE ELSE effected[c]]
    /\ proc' = [c \in Calls |->
                  IF ~handoff /\ owner[AgentOf(c)] = e /\ proc[c] \in {"running", "effected"}
                    THEN "killed" ELSE proc[c]]
    /\ exits' = exits + 1
    /\ UNCHANGED <<durable, execs, keyed, acceptCount, sends>>

Restart(e) ==
    /\ ~alive[e]
    /\ alive' = [alive EXCEPT ![e] = TRUE]
    /\ UNCHANGED <<durable, owner, running, effected, world, history>>

-----------------------------------------------------------------------------
(* Turns *)

\* Inputs are accepted only at a boundary; acceptance is keyed by message id.
Accept(e, a, m) ==
    /\ Owned(e, a) /\ m \in Pending(a) /\ Boundary(a)
    /\ accepted' = [accepted EXCEPT ![a] = @ \cup {m}]
    /\ acceptCount' = [acceptCount EXCEPT ![m] = @ + 1]
    /\ phase' = [phase EXCEPT ![a] = IF @ \in {"Idle", "Ended"} THEN "Ready" ELSE @]
    /\ outcome' = [outcome EXCEPT ![a] = IF phase[a] \in {"Idle", "Ended"} THEN "none" ELSE @]
    \* A reply answers the request call that is waiting for it; a reply to a
    \* cancelled request is still accepted, as a note.
    /\ IF m = "rep" /\ call["ask"] = "started"
         THEN /\ call' = [call EXCEPT !["ask"] = "done"]
              /\ result' = [result EXCEPT !["ask"] = "ok"]
         ELSE UNCHANGED <<call, result>>
    /\ Progress(a)
    /\ UNCHANGED <<issued, queued, outbox, acked, volatile, world, sends, exits>>

\* StepStarted. The provider request itself is volatile: after an exit the
\* new owner simply sends it again (it is a function of history).
Sample(e, a) ==
    /\ Owned(e, a) /\ phase[a] = "Ready"
    /\ phase' = [phase EXCEPT ![a] = "Sampling"]
    /\ Progress(a)
    /\ UNCHANGED <<outcome, issued, call, result, queued, accepted, outbox, acked, volatile, world, history>>

\* StepCompleted: either schedules calls (write ahead of running them) or
\* is the final answer that ends the turn.
Complete(e, a) ==
    /\ Owned(e, a) /\ phase[a] = "Sampling"
    /\ IF ~issued[a]
         THEN /\ issued' = [issued EXCEPT ![a] = TRUE]
              /\ phase' = [phase EXCEPT ![a] = "Calls"]
              /\ call' = [c \in Calls |-> IF c \in CallsOf(a) THEN "scheduled" ELSE call[c]]
              /\ Progress(a)
              /\ UNCHANGED <<outcome, result, queued, accepted, outbox, acked, volatile, world, history>>
         ELSE /\ EndTurn(a, "Done")
              /\ UNCHANGED <<EndTurnKeeps, owner>>

\* CallStarted is journaled before the effect. A request to an agent is
\* committed to the outbox in the same batch (transactional outbox).
StartCall(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ phase[a] = "Calls" /\ call[c] = "scheduled"
    /\ call' = [call EXCEPT ![c] = "started"]
    /\ running' = [running EXCEPT ![c] = Kind[c] \in InProcess]
    /\ IF Kind[c] = "Ask"
         THEN /\ outbox' = [outbox EXCEPT ![a] = @ \cup {"req"}]
              /\ sends' = [sends EXCEPT !["req"] = @ + 1]
         ELSE UNCHANGED <<outbox, sends>>
    /\ Progress(a)
    /\ UNCHANGED <<phase, outcome, issued, result, queued, accepted, acked, alive, owner, effected, world, acceptCount, exits>>

\* The in-process tool does its work. An idempotent tool presents the call
\* id as its key; the world applies a key once.
Execute(c) ==
    /\ running[c] /\ ~effected[c]
    /\ effected' = [effected EXCEPT ![c] = TRUE]
    /\ IF Kind[c] = "Idempotent" /\ keyed[c]
         THEN UNCHANGED <<execs, keyed>>
         ELSE /\ execs' = [execs EXCEPT ![c] = @ + 1]
              /\ keyed' = [keyed EXCEPT ![c] = Kind[c] = "Idempotent"]
    /\ UNCHANGED <<durable, alive, owner, running, proc, history>>

Finish(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ call[c] = "started" /\ effected[c]
    /\ call' = [call EXCEPT ![c] = "done"]
    /\ result' = [result EXCEPT ![c] = "ok"]
    /\ running' = [running EXCEPT ![c] = FALSE]
    /\ effected' = [effected EXCEPT ![c] = FALSE]
    /\ Progress(a)
    /\ UNCHANGED <<phase, outcome, issued, queued, accepted, outbox, acked, alive, owner, world, history>>

\* Recovery of an in-process call that was started but whose executor died
\* (started, not running): safe kinds run again; effectful ones are answered
\* "lost" (it may have partly run) and the model decides.
Retry(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ call[c] = "started" /\ ~running[c]
    /\ Kind[c] \in {"ReadOnly", "Idempotent"}
    /\ running' = [running EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<durable, alive, owner, effected, world, history>>

GiveUp(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ call[c] = "started" /\ ~running[c]
    /\ Kind[c] = "Effectful"
    /\ call' = [call EXCEPT ![c] = "done"]
    /\ result' = [result EXCEPT ![c] = "lost"]
    /\ Progress(a)
    /\ UNCHANGED <<phase, outcome, issued, queued, accepted, outbox, acked, volatile, world, history>>

\* Detached calls run under a supervisor that outlives the executor and
\* records its exit in a spool. No spool means the process never started
\* here, so spawning it (again) is safe in this one-machine model. The code
\* is stricter (a started call without a spool is lost, since it may have
\* run on a computer); see "How the implementation maps to the model".
Spawn(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ Kind[c] = "Detached"
    /\ call[c] = "started" /\ proc[c] = "none"
    /\ proc' = [proc EXCEPT ![c] = "running"]
    /\ UNCHANGED <<durable, volatile, execs, keyed, history>>

\* The command does its work, then exits and records it in the spool. It can
\* be killed in between: then it ran, but nothing says so.
ProcRun(c) ==
    /\ proc[c] = "running"
    /\ proc' = [proc EXCEPT ![c] = "effected"]
    /\ execs' = [execs EXCEPT ![c] = @ + 1]
    /\ UNCHANGED <<durable, volatile, keyed, history>>

ProcExit(c) ==
    /\ proc[c] = "effected"
    /\ proc' = [proc EXCEPT ![c] = "exited"]
    /\ UNCHANGED <<durable, volatile, execs, keyed, history>>

\* A supervised process killed before it finished left a spool with no exit:
\* it may have partly run, so it is answered lost, like an effectful call.
CutOff(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ Kind[c] = "Detached"
    /\ call[c] = "started" /\ proc[c] = "killed"
    /\ call' = [call EXCEPT ![c] = "done"]
    /\ result' = [result EXCEPT ![c] = "lost"]
    /\ Progress(a)
    /\ UNCHANGED <<phase, outcome, issued, queued, accepted, outbox, acked, volatile, world, history>>

Collect(e, a, c) ==
    /\ Owned(e, a) /\ c \in CallsOf(a) /\ Kind[c] = "Detached"
    /\ call[c] = "started" /\ proc[c] = "exited"
    /\ call' = [call EXCEPT ![c] = "done"]
    /\ result' = [result EXCEPT ![c] = "ok"]
    /\ Progress(a)
    /\ UNCHANGED <<phase, outcome, issued, queued, accepted, outbox, acked, volatile, world, history>>

\* All calls answered: the next step may start.
Advance(e, a) ==
    /\ Owned(e, a) /\ phase[a] = "Calls"
    /\ \A c \in CallsOf(a) : call[c] = "done"
    /\ phase' = [phase EXCEPT ![a] = "Ready"]
    /\ Progress(a)
    /\ UNCHANGED <<outcome, issued, call, result, queued, accepted, outbox, acked, volatile, world, history>>

-----------------------------------------------------------------------------
(* Messaging: outbox -> recipient's durable inbox (insert keyed by id),   *)
(* then ack. An exit between the two re-delivers; the key deduplicates.   *)

Deliver(e, m) ==
    /\ m \in {"req", "rep"} /\ Owned(e, From(m))
    /\ m \in Undelivered(From(m)) /\ m \notin queued[To(m)]
    /\ queued' = [queued EXCEPT ![To(m)] = @ \cup {m}]
    /\ UNCHANGED <<phase, outcome, issued, call, result, accepted, outbox, acked, attempts, volatile, world, history>>

Ack(e, m) ==
    /\ m \in {"req", "rep"} /\ Owned(e, From(m))
    /\ m \in Undelivered(From(m)) /\ m \in queued[To(m)]
    /\ acked' = acked \cup {m}
    /\ UNCHANGED <<phase, outcome, issued, call, result, queued, accepted, outbox, attempts, volatile, world, history>>

-----------------------------------------------------------------------------

Executor(e) ==
    \/ \E a \in Agents :
          \/ Acquire(e, a) \/ Accept(e, a, "h1") \/ Accept(e, a, "h2")
          \/ Accept(e, a, "req") \/ Accept(e, a, "rep")
          \/ Sample(e, a) \/ Complete(e, a) \/ Advance(e, a)
          \/ \E c \in Calls : StartCall(e, a, c) \/ Finish(e, a, c) \/ Retry(e, a, c)
                              \/ GiveUp(e, a, c) \/ Spawn(e, a, c) \/ Collect(e, a, c)
                              \/ CutOff(e, a, c)
    \/ \E m \in Msgs : Deliver(e, m) \/ Ack(e, m)

\* Nothing left to do: stutter rather than deadlock.
Quiet == (\A a \in Agents : ~NeedsWork(a)) /\ UNCHANGED vars

Next ==
    \/ \E e \in Executors : Executor(e) \/ Restart(e) \/ \E h \in BOOLEAN : Exit(e, h)
    \/ \E h \in Human : Type(h)
    \/ \E a \in Agents : Stop(a)
    \/ \E c \in Calls : Execute(c) \/ ProcRun(c) \/ ProcExit(c)
    \/ Quiet

\* Executors, tools and processes make progress; a dead executor is
\* eventually restarted (the daemon by systemd, the TUI by the human).
\* Exits, typing and stopping are never forced.
Fairness ==
    /\ \A e \in Executors : WF_vars(Executor(e)) /\ WF_vars(Restart(e))
    /\ \A c \in Calls : WF_vars(Execute(c)) /\ WF_vars(ProcRun(c)) /\ WF_vars(ProcExit(c))

Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

\* A side effect that is not safe to repeat happens at most once, however
\* often and wherever executors die.
AtMostOnce ==
    \A c \in Calls : Kind[c] \in {"Effectful", "Idempotent", "Detached"} => execs[c] <= 1

\* Write ahead: no effect without its CallStarted in the journal.
WriteAhead == \A c \in Calls : execs[c] > 0 => call[c] \in {"started", "done"}

\* "ok" is never invented: the tool ran, or the reply arrived.
HonestOk ==
    \A c \in Calls : result[c] = "ok" =>
        IF Kind[c] = "Ask" THEN "rep" \in accepted["root"] ELSE execs[c] >= 1

\* Only a call that may have partly run comes back "lost": an effectful
\* in-process call, or a supervised one whose process was killed. Read-only
\* and idempotent calls, and supervised ones that survived a hand-off, get
\* their real result after a restart.
LostOnlyEffectful ==
    \A c \in Calls : result[c] = "lost" =>
        \/ Kind[c] = "Effectful"
        \/ Kind[c] = "Detached" /\ proc[c] = "killed"

\* Inputs and messages are delivered at least once and accepted exactly once.
AcceptedOnce == \A m \in Msgs : acceptCount[m] <= 1
SentOnce     == \A m \in Msgs : sends[m] <= 1

\* A lease is only held by a live executor.
LeaseLive == \A a \in Agents : owner[a] # Nobody => alive[owner[a]]

\* Crash loops are bounded.
AttemptsBounded == \A a \in Agents : attempts[a] <= MaxAttempts

\* A parent is never stranded: a child that ended a turn after accepting a
\* request has committed its reply.
ParentNotStranded ==
    ("req" \in accepted["child"] /\ phase["child"] = "Ended") => "rep" \in outbox["child"]

Safety == TypeOK /\ AtMostOnce /\ WriteAhead /\ HonestOk /\ LostOnlyEffectful
          /\ AcceptedOnce /\ SentOnce /\ LeaseLive /\ AttemptsBounded /\ ParentNotStranded

\* Terminal is terminal: an ended or idle agent starts working again only by
\* accepting a new input (never by being resumed).
TerminalStable ==
    [][\A a \in Agents :
         (phase[a] \in {"Idle", "Ended"} /\ phase'[a] \in Working)
            => accepted'[a] # accepted[a]]_vars

-----------------------------------------------------------------------------
(* Liveness (under Fairness and finitely many exits) *)

\* Whatever happens, the system settles: nothing working, nothing queued,
\* nothing unsent.
Settles == <>[](\A a \in Agents : ~NeedsWork(a))

InputsAccepted == \A h \in Human : (h \in queued["root"]) ~> (h \in accepted["root"])

RequestAnswered == ("req" \in outbox["root"]) ~> ("rep" \in accepted["root"])

CallsAnswered == \A c \in Calls : (call[c] = "started") ~> (call[c] = "done")

=============================================================================

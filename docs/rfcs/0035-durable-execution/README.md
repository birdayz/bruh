# Model checking RFC 0035

`DurableExecution.tla` is the state machine; each `.cfg` is one model.
Run with TLC (`tla2tools.jar` from github.com/tlaplus/tlaplus, Java 11+):

```sh
java -XX:+UseParallelGC -cp tla2tools.jar tlc2.TLC -lncheck final \
    -config SafetyDaemon.cfg -workers auto DurableExecution.tla
```

| Model | Executors | Exits | Checks |
|---|---|---|---|
| `SafetyTui.cfg` | TUI only | 3 | invariants, `TerminalStable` |
| `SafetyDaemon.cfg` | daemon + TUI | 3 | invariants, `TerminalStable` |
| `LivenessTui.cfg` | TUI only | 2 | invariants and every temporal property |
| `LivenessDaemon.cfg` | daemon + TUI | 1 | invariants and every temporal property |

Liveness models use fewer exits because checking temporal properties costs much more than checking invariants.

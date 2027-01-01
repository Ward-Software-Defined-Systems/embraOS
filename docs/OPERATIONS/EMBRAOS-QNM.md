# embraOS-QNM (experimental)

A service beside the brain that works from the sealed soul's graph. It builds a dynamical system from that graph, keeps a picture of what the brain and the swarm service tell it of the conversation and the swarm, learns from recorded tool calls while every session is idle, and scores each tool call that changes or sends something. The service is `embra-qnmd`; its mathematics is the library `embra-qnm`, a port of the embraOS-QNM-Core project's classical model, held to that project's own fixtures.

**Experimental.** Every surface that names the feature says so. This is what it means:

- **Off until it is switched on.** `/qnm on` starts the QNM service. Until then the service does not run, nothing listens on its port, and no program of the OS dials it. `embra.qnm=0` on the kernel line keeps it off for a boot whatever the switch says.
- **Switched on, it changes nothing of a turn.** The service is told of turns, memories and tool calls, learns, and scores. What it may change is four parts, each a switch of its own and each off until the operator turns it on ([The four parts](#the-four-parts)).
- **It works from a graph soul.** Under a flat soul the service runs and stands by: it computes nothing and says why.
- **What its figures say of the conversation is not established.** [Limits](#limits) names each place. No measurement of what a part does to a reply stands behind this page: it says what the mechanism is, and nothing of its effect.
- **What it learned stays on the machine.** It is in no backup ([What is kept, and where](#what-is-kept-and-where)).

The command is in [COMMAND-REFERENCE.md](COMMAND-REFERENCE.md) (`/qnm`). This page says how the parts work together.

## What the service works from

| Word | What it is |
|---|---|
| **Arena** | One number a node of the sealed soul's graph. The service moves it forward in time |
| **Charge** | One number a pair of linked nodes, fixed for the life of a soul. It decides how a push on one node reaches another |
| **World graph** | What the service was told of the conversation and the swarm, as nodes and links beside the soul's own: turns, memories, tool calls, the capabilities a Guardian tool asks for, an epoch with its members, its frame and its ledger. It is built anew from what the service is told after each start |
| **Transition** | One tool call with how it ended: the world graph before and after it, and the outcome. The service keeps transitions to learn from |
| **Generation** | The number of the learned model in use. 0 means none was admitted |

The brain tells the service of each message retrieval runs for (a message the operator types, and a swarm turn's work while `/swarm enrich` is on), of each memory the memory tools write, promote or remove, of each link the intelligence makes, and of each tool call with how it ended. What it sends of a text is a list of figures made from it, never the text. With the figures go:

- of a turn: the session's name, the turn's number, and the ids of the memories the turn was shown;
- of a memory: its collection, its id and its tags;
- of a link: its two ends, its relation and its weight;
- of a tool call: the tool's name, the names of the capabilities a Guardian tool asks for, whether it ran or was refused, how long it took, and whether it was a swarm turn's;
- of the swarm, as this instance knows it: a charter's verdict with the provider that judged it, how much of the bound is used, and where the ledger stands.

While the swarm is on, the swarm service tells it what it tells every watcher of the swarm: each member with its name and its link, the epoch's phase, term and leader, each version of the frame, each entry a member's log takes, and where the ledger stands ([EPOCH-SWARM.md](EPOCH-SWARM.md)).

## Switching it on

| Command | What it does |
|---|---|
| `/qnm` | What is switched on, how the service stands, each part's state, and what the gate decided since the brain started |
| `/qnm on` | Starts the service. embrad looks at the switch every five seconds |
| `/qnm off` | Ends the service. What it learned is kept, and each part keeps its switch |
| `/qnm readout\|foresight\|gate\|upkeep on\|off` | Switches one part |

The switches are a record on STATE, `/embra/state/qnm/settings`. The operator's commands write it and nothing else does: no tool changes a switch. A record this release cannot read switches nothing on; `/qnm` says so, and the next switch keeps the unread file beside the new one (`settings.unread`).

The service is started once a soul is sealed. On a machine whose switch is on and that has no soul yet, as after a wipe of DATA, it waits through the setup and Learning Mode and starts with the seal; `/qnm` itself is answered once a session is there. When the soul is sealed again, the service starts again under the new one.

`/qnm`, the status strip's pill and `system_status` say how the service stands, from embrad's record of it (`/run/embra/qnm-status`). None of them asks the service itself.

| `system_status` says | The pill `embra-qnmd` says | What it means |
|---|---|---|
| `off` | `off` | Not switched on |
| `disabled` | `off` | `embra.qnm=0` on the kernel line: off for this boot |
| `waiting` | `off` | Switched on, and no soul is sealed yet |
| `starting` | `down` | Started, and it has not answered yet |
| `standby` | `off` | It runs and computes nothing, and says why: the sealed soul is a flat document, or a graph no system is built from ([Limits](#limits)); or no soul was handed to it, because none is sealed, the trust service refuses it, or what was handed over is not what the seal's hash names. No part is in force |
| `unadmitted` | no word: it is up | It runs, and no learned model is in use: generation 0 |
| `admitted` | no word: it is up | It runs on a learned model, whose generation is shown |
| `degraded` | `fault` | It runs on a new model: its stored ones could not be read |
| `halted` | `down` | It ended three times before it answered, or its invariant check failed again after each of three starts without the model it used. It stays stopped until the switch or the soul changes |
| `unavailable` | `down` | It cannot be started, or its settings could not be read: the reason is shown |
| `unknown` | none | Switched on, and embrad's record is not there |

## The four parts

A part changes a turn only while all of this holds: the service is switched on and runs, the part is switched on, and, for every part but the readout, a learned model is admitted. `/qnm` shows each part as off, on and in force, or on and waiting.

| Part | What it does while it is in force |
|---|---|
| `readout` | A block stands in front of each message retrieval runs for, `<cognitive_state epoch=".." surprise="..">`: a message the operator types, but one of fewer than 15 bytes or a filler word, and a swarm turn's work while `/swarm enrich` is on. Its lines are the service's: its count of stretches of the conversation and whether one just ended, the generation, an energy figure and a surprise figure; the three nodes of the soul with the largest share of the arena's energy; and up to four memories it predicts. The block names its generation, and so it is shown under generation 0 too. A message keeps the block it was sent with: switching the readout off takes none out of the session |
| `foresight` | Memories the service predicts for the next steps join what retrieval found for the message, and the two rankings are merged. One the service predicts with a figure of 0.40 or more, after the discount for a later step, is lifted over the two thresholds a memory has to pass to be shown; the list is cut to its length after that as always. While the service's surprise figure is above 2.5 its predictions are left out ([KNOWLEDGE-GRAPH.md](../MULTI-GRAPH/KNOWLEDGE-GRAPH.md) describes retrieval without this part) |
| `gate` | A tool call that changes or sends something is scored before it runs. One the service scores past its bounds is refused, and the refusal tells the intelligence the figures. One it is unsure of is judged against the soul first, by the model `/swarm judge` names or else the active provider's, and runs on an allow alone ([REPLICANT-CHECK.md](../GUARDIAN/REPLICANT-CHECK.md) describes that judgment for a Guardian tool). Where that model is a native one, the call is not judged: it is refused, and the intelligence is told to ask the operator |
| `upkeep` | When the service says that a stretch of the conversation ended, the brain works on the session's memories behind a turn that ended whole, without the operator asking. It reads the session's eight newest memories that have no node (one whose node could not be written, or was removed) and promotes those of 24 bytes or more to the knowledge graph as observations. A node made so marks one older node of the session superseded where the two share a tag and the new text has at least as many words as the older one and four fifths of them |

While the gate is not in force, every call is scored all the same and runs. `/qnm` counts what came of the scores since the brain started: how many calls to run, how many scored without an admitted model, how many to be judged first, how many to be refused, and how many got no score (the service did not answer in time, or stood by). The service has 40 ms for a score and for the block of a turn, and the first call after a start or a failure up to half a second more for its connection; a call or a turn it does not answer in that time goes on without it, and for half a second after a failure it is not asked.

## Learning, and when a model is admitted

Once a minute the brain looks whether the service may learn: a soul is sealed, no turn runs, the machine is in no running epoch, no session was active in the last five minutes, no GPU that is awake is half busy or has less than 15% of its memory free, and no temperature zone reads 80 °C. Then the service trains a candidate model on the transitions it recorded, on the processor, at the lowest priority the kernel has: up to sixteen steps, and no new step once 1.5 seconds have passed. Below eight recorded transitions nothing is trained.

A candidate is admitted when two things hold. Run forward for 64 steps from each test case, the solver converges and the arena's invariants stay where they began. And the candidate's loss on transitions held out of the training is no more than 1.02 times that of the model in use. An admitted model takes the next generation number, and the model before it is kept.

embrad asks the service at every look how far the arena's invariants have moved from where they began. Past its bound it starts the service again with the word to give up the model in use: the service goes back to the model before it, or to none.

## What is kept, and where

| What | Where | In a backup |
|---|---|---|
| The operator's switches | `/embra/state/qnm/settings` | Yes: a snapshot holds them and a restore brings them back |
| What the service learned under a soul: its models, its transitions, and under an admitted model the arena | `/embra/data/qnm/<the soul's hash>/`, the service's own | No. It is the machine's own: no snapshot holds it, a restore leaves it where it is, and the host's `embraos-backup.sh` leaves `qnm/` out |
| embrad's record of the service | `/run/embra/qnm-status` | No: it is written anew at every boot |
| The service's log | `/embra/ephemeral/embra-qnmd.log`; `system_logs` returns it | No |

What was learned under a soul is used under that soul alone. Under a soul with other contents the service begins without a learned model; the directory of the soul before is kept until the seal after that. A wipe of DATA removes what was learned together with the soul. The tools read nothing under `/embra/data/qnm`.

## The service

- **Its own user.** embrad starts `embra-qnmd` as user and group 50004, without an environment and unable to gain a privilege. Nothing else runs under that id. The service owns its directory on DATA and nothing else.
- **The soul is handed to it.** The service asks the trust service for the sealed soul with its own token and is given the bytes the seal's hash is of. It holds no key of the database and opens no file of STATE.
- **One port, on loopback.** gRPC over TLS on `127.0.0.1:50004`, under the name `embra-qnmd.localhost`. The brain may call everything; the swarm service may send it nodes and links and ask its health; a caller without a certificate may ask its health and nothing else.
- **Never a reason to halt.** The service is no part of the boot's ordered services. A machine boots and works without it, and a fault of the service shows in its pill and in `/qnm`.

## Limits

- **What the arena says of the conversation is not established.** It starts from a fixed vector, the same on every machine, and is read back at a start only under an admitted model. The text of the soul's nodes is not used. What the service is told moves the arena through its model, which at generation 0 is an untrained one. No measurement says what the three nodes the readout names have to do with what was said.
- **One of the gate's figures is fitted to nothing.** The predicted chance that a call fails or is blocked is learned from recorded calls. The stress figure is made by a projection whose own weights no training reaches: it moves with each admitted model and is held against no outcome. The third figure the gate reads is the model's surprise.
- **The foresight figure is the service's own.** No measurement has compared it with retrieval's relevance, and at 0.40 it overrides retrieval's own thresholds.
- **The charge is a count.** A pair's charge is the number of links between its two nodes, and every node weighs the same: no authored table of weights is read.
- **A flat soul, and a graph with a node that has no link or a link from a node to itself, leave the service standing by.**
- **With a large soul the service sees little of the world graph.** Its view of a tool call holds 512 nodes, and the soul's own nodes take their places first.
- **One machine.** What a service learned is not carried to another machine, by a backup or otherwise.

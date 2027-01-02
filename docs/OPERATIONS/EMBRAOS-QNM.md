# embraOS-QNM (experimental)

A service beside the brain that works from the sealed soul's graph. It builds a dynamical system from that graph, keeps a picture of what the brain and the swarm service tell it of the conversation and the swarm, learns from recorded tool calls while every session is idle, and scores each tool call that changes or sends something. The service is `embra-qnmd`; its mathematics is the library `embra-qnm`, a port of the embraOS-QNM-Core project's classical model, held to that project's own fixtures.

**Experimental.** Every surface that names the feature says so. This is what it means:

- **Off until it is switched on.** `/qnm on` starts the QNM service. Until then the service does not run, nothing listens on its port, and no program of the OS dials it. `embra.qnm=0` on the kernel line keeps it off for a boot whatever the switch says.
- **Switched on, it changes nothing of what a turn is sent or does.** The service is told of turns, memories and tool calls, learns, and scores; a call that is scored waits for its score first: up to 250 ms, and up to half a second more where the connection has to be made first. What it may change is four parts, each a switch of its own and each off until the operator turns it on ([The four parts](#the-four-parts)).
- **It works from a graph soul.** Under a flat soul the service runs and stands by: it computes nothing and says why.
- **What its figures say of the conversation is not established.** [Limits](#limits) names each place. No measurement of what a part does to a reply stands behind this page: it says what the mechanism is, and nothing of its effect.
- **What it learned stays on the machine.** It is in no backup ([What is kept, and where](#what-is-kept-and-where)).

The command is in [COMMAND-REFERENCE.md](COMMAND-REFERENCE.md) (`/qnm`). This page says how the parts work together.

## What the service works from

| Word | What it is |
|---|---|
| **Arena** | One number a node of the sealed soul's graph. The service moves it forward in time |
| **Charge** | One number a pair of linked nodes, fixed for the life of a soul. It decides how a push on one node reaches another |
| **World graph** | What the service was told of the conversation and the swarm, as nodes and links beside the soul's own: turns, memories, tool calls, the capabilities a Guardian tool asks for, an epoch with its members, its frame, its ledger, the entries of its members' logs, a charter's verdict and how much of the bound is used. It is built anew from what the service is told after each start |
| **Transition** | One tool call the service scored, with how it ended: the service's view of the world graph and the arena as they were when it was scored, the call, and what followed. The service keeps transitions to learn from. A call it did not score makes none, nor does a call the gate did not let run, nor one whose score it no longer holds when the outcome comes: it holds 64 at a time, and none over a start |
| **Generation** | The number of the learned model in use. 0 means none was admitted |

The brain tells the service of each message with text that the operator types as a turn, but the answer to a deletion's question (and of a swarm turn's work while `/swarm enrich` is on), of each memory that `remember`, `forget`, a promotion or a knowledge tool writes or removes (a merge, a restore and the sweep of orphans are not told), of each link between memories that is declared by `knowledge_link`, by the upkeep or by the brain's own record of a deleted session or of an epoch (the links derived when a memory is written are not told, and no removal of a link is), and of each tool call that ran to its end or that the gate refused. What it tells of a text, and of a memory's tags, is sixteen figures made from the words, never a word of them. With the figures go:

- of a turn: the session's name, the turn's number, and the ids of the memories the turn was shown;
- of a memory: its collection and its id, and for a node made from a memory the link to that memory;
- of a link: its two ends, its relation and its weight;
- of a tool call: the session and the turn it belongs to, the tool's name, the names of the capabilities a Guardian tool asks for, whether it returned a result or an error, whether the gate refused it, and what came of its score; and of a call the service scored before it ran, which is one that changes or sends something, its kind, how long it took and whether it was a swarm turn's;
- of the swarm, as this instance knows it: a charter's verdict with the provider and the model that judged it, how much of the bound is used, and where the ledger stands.

While the swarm is on, the swarm service tells it of the swarm: each member by its number with its link, the epoch's phase, term and leader, each version of the frame with how many terms and kinds it has, each entry a member's log takes and whether it is work, where the ledger stands and how many streams it has, and that an epoch was put away ([EPOCH-SWARM.md](EPOCH-SWARM.md)). It passes on no name of a member and no kind of a message: those are other machines' words.

While a part that reads a frame is in force (the readout or foresight), the brain also asks the service for a frame for each message of the operator's that retrieval runs for. With that question go the vector the in-OS embedding model made of the text, or of the text with a few words of the messages before it where retrieval widened its search so (384 figures; the sixteen figures where there is no such vector), the session's name and the ids of the eight memories retrieval ranks highest. The service computes the frame from them and keeps none of them.

Nothing tells the service of the machine itself: its load, its memory or its GPUs.

The service holds each of the two to what it may tell, at its port. The swarm service tells of the swarm's own kinds under the swarm's own ids, and of nothing else: nothing it relays can stand for a memory, a turn or the machine. Nobody tells it of a node or a link of the sealed soul. A request past the sizes the service keeps (among them 256 KiB as it is sent, 256 nodes, 512 links, an id of 200 bytes), or with a figure that is no number, is refused whole: what the service is told, a call to score, a frame's question and a call's outcome alike. What the service is told waits for its next step in a queue of 64; a telling that finds the queue full is refused at once, and its teller goes on without it. `/qnm` counts the tellings and outcomes of the brain's that the service answered it does not take: against its rules, its queue full, or too large.

## Switching it on

| Command | What it does |
|---|---|
| `/qnm` | What is switched on, how the service stands, each part's state, what the gate decided since the brain started, and how many of the brain's tellings and outcomes the service did not take, once there is one |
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
| `standby` | `off` | It runs and computes nothing, and says why: the sealed soul is a flat document, or a graph no system is built from ([Limits](#limits)); or no soul was handed to it, because none is sealed, the trust service refuses it, or what was handed over is not what the seal's hash names; or what is kept under this soul was written by another release in a form this one does not read. No part is in force |
| `unadmitted` | no word: it is up | It runs, and no learned model is in use: generation 0 |
| `admitted` | no word: it is up | It runs on a learned model, whose generation is shown |
| `degraded` | `fault` | It runs on a new model: its stored ones could not be read |
| `halted` | `down` | It ended three times before it answered; or its invariant check failed again after each of three starts without the model it used; or it ended or stopped answering again after each of three new starts. embrad ends a service that answered and then leaves seven of its looks in a row without an answer, and counts these ends and silences anew once the service has answered for ten minutes. One that was started and answers none of sixty-one looks is ended too, which counts as an end before an answer. It stays stopped until the switch or the soul changes, or the machine boots again |
| `unavailable` | `down` | It cannot be started, or its settings could not be read: the reason is shown |
| `unknown` | none | Switched on, and embrad's record is not there |

## The four parts

A part changes a turn only while all of this holds: the service is switched on and runs, the part is switched on, and, for every part but the readout, a learned model is admitted. `/qnm` shows each part as off, on and in force, or on and waiting.

| Part | What it does while it is in force |
|---|---|
| `readout` | A block stands in front of each message of the operator's that retrieval runs for, `<cognitive_state epoch=".." surprise="..">`: a message with text that the operator types as a turn, but one of fewer than 15 bytes, a filler word or the answer to a deletion's question. A swarm turn's work has none. Its lines are the service's, without a control character or an angle bracket and cut at 2,048 characters: its count of stretches of the conversation and whether its figures are past the point where it counts a new one, the generation, an energy figure and a surprise figure; the three nodes of the soul with the largest share of the arena's energy; and up to four memories it predicts. The block names its generation, and so it is shown under generation 0 too. A message keeps the block it was sent with: switching the readout off takes none out of the session |
| `foresight` | Memories the service predicts for the next steps join what retrieval found for a message of the operator's, and the two rankings are merged. What a `knowledge_query` call answers and what a swarm turn is handed before its work are retrieval's alone. One with a figure of 0.05 or less is left out, and nothing joins unless the frame itself says that its model is an admitted one. One the service predicts with a figure of 0.40 or more, after the discount for a later step, is lifted over the two thresholds a memory has to pass to be shown; the list is cut to its length after that as always. While the service's surprise figure is above 2.5 its predictions are left out ([KNOWLEDGE-GRAPH.md](../MULTI-GRAPH/KNOWLEDGE-GRAPH.md) describes retrieval without this part) |
| `gate` | A tool call that changes or sends something is scored before it runs. One the service scores past a bound at which it holds a call (its stress figure at 2.5, or its predicted chance of a block at 0.85) is not run, and the intelligence reads both figures with the refusal. One it is unsure of (its stress figure at 1.0, its predicted chance of failure at 0.55, or its surprise figure at 1.25) is judged against the sealed soul first, in the isolated call a Guardian tool is judged in ([REPLICANT-CHECK.md](../GUARDIAN/REPLICANT-CHECK.md)) and by the active provider's model, a native one as any other. The judge is shown the tool and each of its arguments, cut to its first 800 characters and with the stored secrets masked, and none of the service's figures. The call runs on an allow alone: on any other verdict, on a judgment that gave none, and where the soul cannot be read or the judge cannot be asked, it is not run. A call the gate did not let run is told to the service as refused and makes no transition. Every refusal tells the intelligence not to repeat the call as it is and that the operator decides whether it runs with the gate off. The wait for a judgment is part of the call, and the operator's stop ends it. A score with a figure that is no number decides nothing |
| `upkeep` | When the service, told something, answers that a stretch of the conversation ended, the brain works on the session's memories without the operator asking: behind the turn on a message with text that the operator typed, where the model ended that turn itself. Behind a briefing, a reminder's or a job's turn, `/continue`, a deletion's turn, a swarm turn, and a turn that was stopped, cut or ended early by the provider, it does not, and what the service said then is not kept for a later turn. It reads the session's eight newest memories that have no node and promotes those of 24 bytes or more to the knowledge graph as observations. A memory whose node was removed with `knowledge_unlink_node` is left as it is; a removal from before this release left no mark, and such a memory is promoted like one whose node was never written. A node made so marks one older node superseded: the first of the session's 32 newest nodes, not superseded yet, that shares a tag with it and four fifths of whose words the new text holds, where the new text has at least as many words, at least three, and not the very same (a word is a run of three letters or digits, or more). What a run wrote it tells the operator in a notice: each node it made and each pair of nodes it marked, by their ids, with the tools that remove them and the switch. The notice waits for a console as the OS's other notices do, and goes to the brain's log where 64 wait already |

While the gate is not in force, every call is scored all the same and runs. `/qnm` counts what came of the scores since the brain started: how many calls to run, how many scored without an admitted model, how many to be judged first, how many to be refused, and how many got no score: the service did not answer in time or answered with an error, stood by, was not asked in the half second after a failure, or answered with a figure that is no number. The service has 250 ms for a score and for the block of a turn, and the first call after a start or a failure up to half a second more for its connection; a call or a turn it does not answer in that time goes on without it, and for half a second after a failure it is not asked.

## Learning, and when a model is admitted

Once a minute the brain looks whether the service may learn: a soul is sealed, no turn runs, the machine is in no running epoch, no session was active in the last five minutes, no GPU that is awake is half busy or has less than 15% of its memory free, and no temperature zone reads 80 °C. Then the service trains a candidate model on the transitions it recorded, on the processor, at the lowest priority the kernel has: up to sixteen steps, and no new step once 1.5 seconds have passed. Nothing is trained below eight recorded transitions, or below four once a model was admitted.

A candidate is admitted when two things hold. Run forward for 64 steps from each test case, the solver converges and the arena's invariants stay where they began. And the candidate's loss on transitions held out of the training is no more than 1.02 times that of the model in use. An admitted model takes the next generation number, and the model before it is kept. It is written to the disk before it is used, and one that cannot be written is not used.

embrad asks the service at every look how far the arena's invariants have moved from where they began. Past its bound it starts the service again with the word to give up the model in use: the service goes back to the model before it, or to none.

## What is kept, and where

| What | Where | In a backup |
|---|---|---|
| The operator's switches | `/embra/state/qnm/settings` | Yes: a snapshot holds them and a restore brings them back |
| What the service learned under a soul: its models, its transitions, and under an admitted model the arena | `/embra/data/qnm/<the soul's hash>/`, the service's own | No. It is the machine's own: no snapshot holds it, a restore leaves it where it is, and the host's `embraos-backup.sh` leaves `qnm/` out |
| embrad's record of the service | `/run/embra/qnm-status` | No: it is written anew at every boot |
| The service's log | `/embra/ephemeral/embra-qnmd.log`; `system_logs` returns it | No |

The directory of a soul names the form its files have. While DATA has less than 256 MiB free the service records no transition, keeps no arena and admits no model. What it writes at a start it writes all the same: its marks, a transitions file that is repaired or cut back, a model put back in place of a damaged one or of one embrad had it give up.

What was learned under a soul is used under that soul alone. Under a soul with other contents the service begins without a learned model; the directory of the soul before is kept until the seal after that. A wipe of DATA removes what was learned together with the soul. The tools read nothing under `/embra/data/qnm`.

## The service

- **Its own user.** embrad starts `embra-qnmd` as user and group 50004, without an environment and unable to gain a privilege. Nothing else runs under that id. The service owns its directory on DATA and nothing else.
- **The soul is handed to it.** The service asks the trust service for the sealed soul with its own token and is given the bytes the seal's hash is of. It holds no key of the database and opens no file of STATE.
- **One port, on loopback.** gRPC over TLS on `127.0.0.1:50004`, under the name `embra-qnmd.localhost`. The brain may call everything; the swarm service may tell it of the swarm and ask its health; a caller without a certificate may ask its health and nothing else.
- **A part of it that fails ends it.** Where the part that keeps the service's state, or the learner, ends in a fault of the program, the process ends and embrad starts it again. A step that cannot be made, and a score or a frame that fails, is answered as an error, and the service goes on. Told to end, the service writes out what it recorded and, under an admitted model, the arena; it ends within three seconds whether or not that came through, and embrad gives it five.
- **Never a reason to halt.** The service is no part of the boot's ordered services. A machine boots and works without it, and a fault of the service shows in its pill and in `/qnm`.

## Limits

- **What the arena says of the conversation is not established.** It starts from a fixed vector, the same on every machine, and is read back at a start only under an admitted model. The text of the soul's nodes is not used. What the service is told moves the arena through its model, which at generation 0 is an untrained one; under `degraded` the arena moves by the soul's graph alone. No measurement says what the three nodes the readout names have to do with what was said.
- **What an admitted model shows.** Admission shows two things. The solver converged with the candidate from its two test cases, which are fixed vectors over the soul's own nodes and hold nothing the service was told. And on the newest quarter of the recorded calls, at least one of them and at most eight, the candidate's loss was no more than 1.02 times that of the model in use, where a part of each model's loss is its distance to a target encoder of its own and not to a common reference. With the eight calls it takes to begin, that is a model trained on six calls at most and held against two, and each pass after it can admit another. It shows nothing of what the figures mean. A part that waits for an admitted model waits for this.
- **What the gate's figures rest on.** Four figures decide. The stress figure and the predicted chance of a block hold a call; the stress figure, the predicted chance of failure and the surprise figure send one to be judged. The stress figure is made by a projection whose own weights no training reaches: it moves with each admitted model and is held against no outcome. The chance of failure is learned from recorded calls, where a failure is a call that returned an error: a tool that says in words that it could not do what it was asked counts as one that returned a result. The chance of a block is learned from no example, since no recorded call is marked as blocked: a call the gate refused is not recorded. A hold therefore rests on the stress figure.
- **The foresight figure is the service's own.** No measurement has compared it with retrieval's relevance, and at 0.40 it overrides retrieval's own thresholds.
- **The upkeep decides by counting words.** Elsewhere in the knowledge graph a node is marked superseded by the intelligence's own judgment, and a link made from similarity alone is an offer ([KNOWLEDGE-GRAPH.md](../MULTI-GRAPH/KNOWLEDGE-GRAPH.md)). The upkeep's rule has been held against no set of judged pairs.
- **The charge is a count.** A pair's charge is the number of links between its two nodes, and every node weighs the same: no authored table of weights is read.
- **A flat soul, and a graph with a node that has no link or a link from a node to itself, leave the service standing by.**
- **With a full view the service scores slowly and keeps few calls, and a large soul fills the view by itself.** Its view of a tool call holds 512 nodes, taken from the soul's own nodes, the nodes of what the service was told last, the 32 other nodes with the newest time, and what lies within two links of any of those. The soul's own take their places first, then the nodes told last, then what the service keeps in view of a swarm by rule (its members, its charter, its ledger's head, a charter's clearance), then the rest, the nearer first. A score's cost and a transition's size follow the view. On the x86_64 processor it was measured on, the whole request for a score took about 6 ms with a view of 132 nodes (a made-up soul of 100 and the 32 newest nodes it was told of) and about 40 ms with a full view (a made-up soul of 480), and the request for a turn's block about 6 ms and 24 ms. The brain waits 250 ms for either. On a processor where the request takes longer than that, every score comes late: a late one is dropped, none is asked for in the half second after it, and `/qnm` counts the calls that ran without one. A recorded transition holds two views: 181 KiB at the smaller one, of which the service keeps 64, and 770 KiB at a full one, of which the 16 MiB file of transitions holds 21, and 15 once it was cut back. Under a smaller soul the view grows with what the service is told, up to the same 512 nodes. Two hand-run tests print the times and the sizes for the machine they run on: `cargo test -p embra-qnmd --release --test mtls_load_decoupling -- --ignored --nocapture the_whole_of` the whole request, and `cargo test -p embra-qnmd --release --test measure -- --ignored --nocapture` the computing alone and a transition's size.
- **One machine.** What a service learned is not carried to another machine, by a backup or otherwise.

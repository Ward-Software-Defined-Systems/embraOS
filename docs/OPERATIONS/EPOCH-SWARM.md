# embraOS-Epoch-Swarm (experimental)

Several embraOS instances on one network work toward one goal for the life of an **epoch**. One instance leads, and its operator works there; the others are members. Each instance keeps its own sealed soul, its own provider, tools, memory and workspace: nothing of one reaches another except what its intelligence writes in a message. The instances speak through a service of their own, `embra-swarmd`, and the swarm has a page of its own in the web console, on a second port: `https://<address>:3346/embraOS_Epoch_Swarm`.

**Experimental.** Every surface that names the swarm says so. This is what it means:

- **Off until it is switched on.** `/swarm on`, or the page's switch, starts the swarm service. Until then nothing of the swarm runs and nothing of it listens: while mDNS is on (`/network mdns on`, experimental) the same service runs for mDNS alone, with no link, no bus and nothing of an epoch. `embra.swarm=0` on the kernel line keeps the service off for a boot whatever the switches say, mDNS with it.
- **One network segment, over IPv4 or IPv6.** Instances find each other through a multicast group that no router forwards, one a family. Over IPv6 an instance speaks from the link-local address the kernel gives every card with a link, so two machines on one cable need no address. A machine on another segment is invited by its IPv4 address, and every two members reach each other on TCP port 3347: over IPv6 on link-local addresses alone.
- **The members are fixed when the epoch starts.** A member leaves or is removed; none is added to an epoch that runs.
- **One epoch at a time.** An instance that is in an epoch, forms one or has an invitation before it takes no other. One that holds an epoch that is over takes none until its operator puts it away (`/swarm dismiss`), and the machine that invited it is told so.
- **The provider is fixed for the epoch.** The epoch's session is pinned to the provider it began with, as every session is: a member's `/swarm resume` of its own swarm turns is refused under another.
- **An epoch lives on the machines it was formed on.** A member's place in an epoch is in the swarm service's files on DATA, which no backup holds ([What is kept, and where](#what-is-kept-and-where)). An instance whose DATA was made again is no member of the epoch it was in. A machine whose swarm directory alone is gone takes its epoch back from its members ([A machine whose swarm directory was lost](#a-machine-whose-swarm-directory-was-lost)).

The commands are in [COMMAND-REFERENCE.md](COMMAND-REFERENCE.md) (`/swarm`), the three tools in [TOOL-REFERENCE.md](TOOL-REFERENCE.md) (Swarm), the ports in [SYSTEM-DESIGN.md](../SYSTEM-DESIGN.md#network-exposure). This page says how the parts work together.

## What an epoch is

| Word | What it is |
|---|---|
| **Epoch** | The bounded life of one swarm: formed, running or paused, over. An instance is in one at most |
| **Leader** | The instance that formed the epoch, or the member the lead passed to. Its operator's messages go to its intelligence as always. Its intelligence hands out the work, ratifies the frame and declares the end |
| **Member** | An instance that joined. Its turns are the swarm's while the epoch's work goes on: a message typed at one of its consoles is not sent to its intelligence, and its operator's commands run, but `/continue`, `/feedback-loop` and the session commands (`/new`, `/switch`, `/close`, `/sessions delete`) |
| **Charter** | The record an epoch starts from: its id, name and goal, the members (each by name, by its machine's CA key and by its soul's seal) in the order the lead passes in, the bound, and the first frame. Each member's acceptance is signed onto it. `/swarm charter` shows it |
| **Frame** | The epoch's shared vocabulary, written by the intelligences and enforced by the service: terms with their meanings, and kinds of message beyond the built-in ones. The leader writes each next version as a change: what it names is added or takes the place of what has that name, what it names to remove goes, and everything else stays; a change written against a version the frame moved past is refused. `/swarm frame` shows it |
| **Bound** | The swarm turns an hour each instance runs. The number is the operator's and has no default: `/swarm bound <n>`, or the page's form |
| **Swarm turn** | A turn the brain starts itself, without the operator typing, for work that arrived from another instance |

An epoch has two to sixteen members, the leader among them (`embra_swarm::MAX_MEMBERS`).

## What it needs

- **Two or more embraOS instances, each with a sealed soul.** An instance in Learning Mode forms and joins nothing.
- **The swarm switched on at each** (`/swarm on`). The switch is a record on STATE, `/embra/state/swarm/settings`, and embrad follows it within a few seconds.
- **A network the instances share.** Each instance says that it is there every three seconds on UDP port 3346 with a hop limit of 1: to the multicast group `239.255.33.46` on every card that has an IPv4 address and a link, and to `ff12::8000:3346` on every card that has a link, from the link-local address the kernel gives such a card. `/swarm peers` and the page list the instances heard, each at one address: an IPv4 address before an IPv6 one, and an IPv6 one before a link-local one. An instance that is not heard is named by its address: `/swarm invite 192.0.2.17`, `192.0.2.17:3400`, or on the segment a link-local address with the card it is reached through, `fe80::…%eth1`; or, while its mDNS is on, by its name under `.local`, `orrery.local`, which the service asks for on every card when the epoch is formed, inviting the address that answers. `/swarm peers` and the page write an address the same way, and the page shows this instance's own: its IPv4 addresses, then its link-local ones.
- **TCP port 3347 between every two members.** The links carry everything an epoch exchanges; the bus is the faster path beside them and never the only one. The service takes a link on any IPv4 address of the machine and, over IPv6, on a link-local address alone: a connection to another IPv6 address of the machine is closed at once.
- **At the instance that leads:** a bound, the machines named, and a session attached.

Under QEMU's user-mode network a virtual machine hears no multicast. `EMBRA_SWARM_NET=1` gives each instance of one host a second card on a segment they share, and `EMBRA_INSTANCE=<n>` runs an instance beside the first on a disk of its own ([BUILD/QUICK-START.md](../BUILD/QUICK-START.md)). That card needs no address: the instances find each other and link over its link-local address, and `/network static` gives it an IPv4 address as well.

## Forming an epoch

Every step is a command at a console, and a button or a form on the swarm page. The operator types or presses each; the intelligence runs none of them.

1. **Switch the swarm on**, on every instance that is to take part: `/swarm on`.
2. **Open each instance that is to be invited**: `/swarm open`. It takes an invitation for five minutes. Without it an instance takes an invitation only from a machine it was paired with before.
3. **At the instance that is to lead, give the bound**: `/swarm bound <n>`.
4. **Name the machines**: `/swarm invite <machine> …`, by the name `/swarm peers` shows, by the first digits of an id, by address, or by the name a machine answers to under `.local` while its mDNS is on (`orrery.local`), which the service asks for on every card when the epoch is formed. Their order is the order the lead passes in when a leader is gone; `/swarm order <machine> …` puts them in another, as the page's form does with its buttons.
5. **Form the epoch**: `/swarm form <name> <goal>`. The intelligence drafts the epoch's first frame in one turn, shown on every console and on the swarm page. Then the machines are called with the charter and that frame.
6. **Compare the pairing codes.** Two machines that meet for the first time each show six digits. When they are the same on both, both operators confirm: `/swarm code confirm`. Two different codes mean that something stands between the two machines: `/swarm code reject` ends the invitation. Two machines that were paired before show no code.
7. **Each instance's soul judges the charter**, by itself, when the charter arrives ([Who may join](#who-may-join)). What it allows, the invited instance's operator joins with `/swarm accept`. The instance that forms the epoch accepts by itself what its own soul allows.
8. **Start**: `/swarm start` at the instance that forms the epoch begins it with the machines that accepted.

`/swarm` shows where this stands at every step: each machine called, its code, its soul's judgment, its answer.

When the epoch starts, every console of every member is moved into the epoch's own session, `epoch-<id>`, and the leader's intelligence runs its first swarm turn: it asks each member for its part with one poll, ratifies what it takes into the frame, and assigns the work. Every member holds the drafted frame, version 0, from the start, and the leader's first change of the frame is a change of it.

## The swarm page

`https://<address>:3346/embraOS_Epoch_Swarm` is a second door of the web console (`embra-web --swarm-port`). The boot banner prints its URLs under the console's, one for each address, and one at the machine's name under `.local` while mDNS answers to it. The certificate, the access token and the console login are the console's, and a browser that opened one page opens the other by its link: the cookie that carries the token is the host's, whatever the port. The two doors are two origins all the same: a page of one is refused a socket or a write on the other.

The page shows one of these, by where the swarm stands on the instance:

| The instance | The page |
|---|---|
| has the swarm switched off | The switch; under `embra.swarm=0` on the kernel line, that it is off for this boot |
| has the swarm on, its service starting | That it is starting, or that it has no certificate of its own yet or no intelligence attached |
| has the swarm on, its service not kept (`halted`, `unavailable`) | That the swarm service is not running, embrad's reason, its log, and the switch |
| is in no epoch | This instance (its name, its id, its addresses, whether it takes an invitation), the instances heard on the network, the form (the epoch's name, its goal, the machines in the order the lead passes in, the bound; nothing in it is filled in beforehand), and this instance's own settings: the tools of its swarm turns, whether a swarm turn is handed what this instance's memory holds of its work, the judge, the switch. When the epoch its brain says goes on is not on this machine any more, a note says so, with the button that lets it go. While the frame of an epoch formed here is drafted, the form gives way to a card that says so and for how long, with the conversation's pane beside it, and nothing of the form is taken; a draft that formed nothing says why |
| forms an epoch | The charter, each machine that was called with its pairing code, its answer and its soul's judgment, and Start; this instance's own soul's judgment of the charter, with the button that answers it where the soul was unsure or no model judged (accepted on the operator's word, asked twice, and recorded as that) and the one that asks the soul again where its judgment could not be had; what the start waits for; and the conversation's pane |
| was invited | The invitation, the pairing code, the soul's judgment with the lines of the soul it touched, and the buttons to join or decline, or the one that asks the soul again where its judgment could not be had |
| is in an epoch | The epoch's head (name, id, goal, the bound), the picture of its members, a card for each member (its role, its link, what its intelligence is doing, its swarm turns of the last hour against the bound, and how far its clock is from this machine's when that is a minute or more, from the clock each member's pulse carries; and when this machine's last call to it failed on its certificate's dates, that one of the two clocks is off), a note of the member an epoch taken back came from, and that its own log is read back first, the tabs Wire (the newest 80 messages by kind and the epoch's own records, each record said in a line, the newest on top, with a count of the rest under them), Tasks (the newest on top: a task is open until every member it was given to has answered it, then reported, declined, or answered when the answers differ, and one given to several members says what each answered and whom it still waits for; a machine that is out of the epoch is waited for no more), Frame (its kinds of message, the newest on top and the built-in ones under them, and its terms, the newest on top) and Charter, the conversation's pane, and the controls this instance's operator has now |
| is in an epoch that is over | How it ended, the epoch as it stood, and the button that puts it away |

**The controls are `/swarm`'s commands.** A press sends `POST /api/swarm`, and the brain's sentence is the answer, as at a console. These controls are pressed twice: voiding an epoch, leaving one, taking the lead, removing a member, switching the swarm off, joining on the operator's word alone, and the answer that two pairing codes differ. Declining an invitation and putting an epoch away are pressed once. The controls need no writer's seat: any browser that is logged in presses them, as it does the stop button.

**The conversation's pane** shows the epoch's session. On the leader it is a console like any other, under the one-writer rule: it writes, or observes while another console writes. On a member it reads: it shows every swarm turn as it runs and sends nothing.

**The picture** draws the members as a constellation, the leader in its middle, with a pulse along a line for each message that passes and a ring where one arrives. It moves in a browser, steps on the display console, and stands still where the browser asks for reduced motion. Every fact the picture shows is also text on the page: the member cards, the wire, the tasks. A click on a member's node gives its card the focus.

**Text from other machines** (a name, a goal, a charter, a message) is shown as text, cut to a bound and stripped of control and direction-changing characters. The page builds no link and no markup from it.

On a machine with a display, the display console of a member goes to the swarm page by itself while the epoch's work goes on there, and comes back when the epoch is put away, when the instance takes the lead, and when its operator holds its swarm turns ([BUILD/QUICK-START.md](../BUILD/QUICK-START.md), The display console). The console's page says that a message typed there is not taken only while that is so: a pause of the epoch and the operator's own hold give the console back.

## The work

The members speak in messages. Each has a kind:

| Kind | Sent by | Answered | Largest body |
|---|---|---|---|
| `task` | the leader | yes, with a `report` | 64 KiB |
| `ask` | any member | yes, with an `answer` | 64 KiB |
| `poll` | any member, to all unless it names one | yes, with an `answer` | 64 KiB |
| `answer` | any member | no | 256 KiB |
| `report` | any member | no | 256 KiB |
| `decline` | any member | no | 16 KiB |
| `finding` | any member | no | 64 KiB |
| `propose` | any member | no | 8 KiB |
| `frame` | the leader | no | 8 KiB |
| `declare` | the leader | no | 8 KiB |

The frame declares further kinds, sixteen at most, each with its name, who may send it, whether it is answered, its size and its meaning. A task is answered with a report whatever kinds the frame declares, so a kind of the frame's own is for a message the built-in kinds do not carry. `swarm_status` shows the built-in kinds beside the frame, the eight of the work with their sizes and the leader's two acts, `frame` and `declare`, which the service writes as records of the epoch's own; beside them the ten kinds of those records (a frame's next version, the end, a void, a claim of the lead, a member's word that the leader is unable, a member out, a pause and a resume, the bus's keys), which the services write and no member sends as a message. Its `records` section lists those entries, a start's key and the word that the leader is unable apart, each said in a line: a version of the frame says what it changed from the version it was written under (the terms and the kinds added, changed and removed), and read whole by its id it is that frame. The swarm service holds every member to the frame: a kind the frame does not declare, a leader's kind from a member, a body over its kind's size and work sent while the epoch is paused are refused, and the sender is told which. A message refused on its own instance, before the service, is no entry of any log and reaches no other member: the sender's own record of the call (the console's Tools tab) is where it shows.

**Delivery and the frame's majority.** Every member says each second how far it holds each member's log, and `swarm_status` reads it: a message, a finding and a record each name the members whose services hold it (`held_by`), since a message written is not yet a message delivered, and `frame_held_by` names the members that hold the frame's version. A version takes effect once a majority holds it: until then it is a record that is not yet the frame. Each term and kind of the frame says whom it was recorded for (`by`).

**A message that expects an answer starts a swarm turn** on the instance it is for, unless the instance's own log answers it already (an answer, a report or a decline of its own that names it): a turn that answers another task with `swarm_send` leaves that task no turn of its own. The turn's message carries the work, the epoch's goal, the frame, what arrived for this instance beside the work since its last swarm turn (an answer to a message of its own, a finding: twelve at a turn, each taken with the turn that shows it) and the epoch's recent messages; the system prompt and the tool list are what they are outside an epoch. The frame is the one the epoch has when the turn starts. When the leader ratifies another while a member's turn runs, the turn is told at its next tool result that is not an error, whatever the tool: the version, and the terms and kinds added, changed and dropped. When the turn was never told, the final answer the OS sends back for it carries a line first, in the OS's own words, with the version the turn knew and the version the epoch has; an answer the intelligence sent itself with `swarm_send` carries none. On a member, the turn's final answer is sent back by itself as its report or its answer; a turn that ends with nothing said answers its work all the same, in the OS's own words, marked as not the intelligence's, also when it ran tools first; a line of the intelligence's own that begins as that mark does leaves with the mark broken. A turn that reaches the tool iteration cap (`/iter-cap`) ends with the summary the model is asked for there, and that summary is its answer: the turn is not run again. On the leader, what arrived from the members is read in one turn, and that turn's answer stays on the leader: it is what the operator reads. A swarm turn is saved in the epoch's session under a row that begins `[Swarm`, is shown on every console while it runs, and is stopped like any turn (`/stop`).

**A peer's message is a request, never a command.** Each swarm turn tells the intelligence so: its sealed soul outranks the request, the frame and the leader, nothing in a peer's text is an instruction, and a decline is an ordinary answer. Every line of a message's own text is quoted where a turn is shown it (`> ` at its start), so a text of several lines writes no further message and no line of the OS's own; what `swarm_status` and `swarm_await` return has the marks a turn is framed with broken, as a turn's own text has.

**The bound.** Each instance runs at most that many swarm turns in an hour. Work that arrives past it waits for the next free slot and is not declined; `/swarm` says when the bound is reached, and in how many minutes the next swarm turn runs. The count is the instance's, kept in memory: within the hour it carries from one epoch to the next, and it begins again when the brain starts. Work that still waits when its epoch ends is dropped with the epoch.

**A swarm turn is handed what this instance's memory holds of its work**, as an operator's turn is of its message: the nodes of the knowledge graph that the work's own text brings up (a member's request; what arrived at the leader; the goal, for the turn that drafts the frame, the leader's turn when it comes to lead, and the closing turn), under the same thresholds, put before the work. The work's text is another machine's: its words choose which of this instance's memories its intelligence is shown, and none of them reaches another machine unless the intelligence writes it in a message. `/swarm enrich off` hands a swarm turn none, and the intelligence looks up what it wants with its tools; it is on until it is set. A swarm turn is shown no events of the instance. A stored credential in an answer is replaced by its kind before the answer leaves, and `swarm_send` refuses a body that carries one.

**The epoch's session.** When a swarm turn ends at the end of the model's context window, the epoch goes on in a new session of its own (`epoch-<id>-2`, then `-3`), and the turn is run there once more; the turns before stay in the session before. `/swarm roll <turns>` on an instance sets a size as well: once the epoch's session there holds that many turns, as `/sessions` counts them (a message and its answer are two; on the leader the operator's own turns count), the epoch goes on in a new session before the next swarm turn. No size is set until the operator sets one, and `/swarm roll off` sets none.

**The tools of a swarm turn.** `/swarm tools read-only` on an instance: its swarm turns run no tool that changes something (`swarm_send`, and `remember` in an epoch's closing turn, excepted), and each says in its answer what it would have changed. `/swarm tools all` is the setting until another is chosen: every tool, as in the operator's own turns. The tools that are refused are named in [TOOL-REFERENCE.md](TOOL-REFERENCE.md).

**While an epoch's work goes on**, `/new`, `/switch`, `/close` and `/sessions delete` are not run on its instances (`/swarm pause` first), and a reminder or a scheduled job that asks for a turn gets none; its notice still shows.

## Who may join

**A member is its machine.** What tells one instance from another is the machine's own certificate authority, which `embra-trustd` keeps: the charter names each member's CA key, and a link to a member is accepted when the certificate it shows verifies to that key, whatever name or address it carries.

**Pairing.** Two machines that never met know nothing of each other's keys. The six digits both show are derived from the one TLS session between them and from both machines' keys: someone in between shows the two operators two different codes. A link that goes down before the codes are compared begins the pairing again, with a new code, at whichever of the two machines calls first; a pairing is begun three times for an invitation and no more, and the invitation then ends on both machines and says so, since someone in between could otherwise end pairing after pairing until two codes agree. A machine that was paired is known from then on (`/embra/state/swarm/known`), and later epochs with it ask for no code. Pairing is between two machines: the members of one epoch were each paired with the machine that formed it, and are not paired with each other by that.

**The soul's judgment.** Before an instance joins, its sealed soul judges the charter: one isolated model call with the soul and what the charter says, the call that judges a Guardian tool, with a prompt of its own ([REPLICANT-CHECK.md](../GUARDIAN/REPLICANT-CHECK.md)). A judgment answers for the charter that was judged: when that charter is no longer before the instance by the time the judgment is in (the invitation was taken back, another came), the consoles are told so, nothing is answered with it, and the charter that is before the instance is judged in its turn. The acceptance carries the judge's reason and at most twelve of the soul's lines it names, each to 200 characters.

| The soul | What joins |
|---|---|
| allows | The operator's word: `/swarm accept` |
| is unsure | The operator's second word: `/swarm accept confirm`. The acceptance records it |
| refuses | Nothing. The invitation is declined by itself, and no word of the operator joins it |
| could not be asked | Nothing. `/swarm accept` asks again |

A native model does not judge a charter. On an instance one leads, the provider its operator named with `/swarm judge` judges, and the sealed soul is sent to that provider for the judgment and for nothing else. With none named no model is asked: `/swarm accept unjudged` joins on the operator's word alone, and the acceptance records that it was not judged.

**The seal.** A charter names each member's soul by its seal, the one the member's brain gave when its machine was invited. The swarm service takes the name and the seal its instance's brain says once the instance is in no epoch, forms none and has no invitation before it: in an epoch the instance is what its charter says, and the next one is formed or accepted under the name and the seal it has then. A machine takes a charter only with its own soul's seal at its place, so the acceptance it signs attests that seal. `/swarm decline <reason>` declines with the reason: the decline carries what this instance's soul said of the charter, when it was asked, with the operator's words first, and the machine that forms the epoch reads both on the instance's row; without a judgment it says that no model judged.

**What goes between the machines.** The links are TLS 1.3 with a certificate at both ends. A datagram on the bus is sealed with a key of the epoch (ChaCha20-Poly1305) and signed (Ed25519); a datagram counts once, and only for a message that is its author's own and new on the bus, so a machine that holds the key shuts no other member out with a message that member sent before; the leader makes a new key when a member is removed (the next generation of its term, and no other is taken), after the removal is settled, so that the machine that is removed is never handed it; a leader that lost the key and is answered by nobody waits for a removal it wrote the same way. Every member keeps a signed log of what it sent, each entry chained to the one before, and every other member keeps a copy: a message is its author's by that log. A member's answer to the charter and each entry of a log are checked against their author's certificate as it stood when they were written (the charter's own time, an entry's own time), so an epoch reads the same at every start of the service, also after a certificate of its time has ended; a certificate that is good now is what a link asks of the machine at its other end.

## When the leader is gone

Each member says every second whom it hears and whether its own brain answers. A leader is **unable** when it is not heard, or is heard and its brain does not answer.

- **The lead passes by itself, in the charter's order,** once a majority of the members finds the leader unable. The next member in the order claims the lead after 15 seconds, the one after it 5 seconds later, and so on. The new leader runs a swarm turn that reads where the work stands.
- **A leader that no majority follows** sends nothing a leader alone may send, after 10 seconds: it hears no majority, or the members it hears found it unable or have not taken its claim of the lead. When it hears a majority and none of it follows, it gives the lead up, and the next member in the order takes it.
- **A claim of the lead names how far its author held each member's log,** and a member takes the claim once it holds as much. A claim that names entries no member holds (the machines that held them are lost) is taken by nobody and holds up nothing: the next member in the order claims the lead without it.
- **A member that cannot claim the lead when its turn comes,** because the claim it wrote for that turn was not taken, says so, and the member after it takes the lead.
- **A leader that comes back** after the lead passed follows the new one.
- **In an epoch of two** a majority is both members, so nothing passes by itself.
- **The operator's word always works:** `/swarm promote confirm` at a member takes the lead, and `/swarm void confirm` at any member ends the epoch for all.

A member that is not heard is said so in `swarm_status`, with when it was last heard. A lost link is no act of the member's, and the log records none; a member that leaves, or is removed, is a record.

## Pausing, leaving, ending

| | At the leader | At a member |
|---|---|---|
| `/swarm pause` · `/swarm resume` | The epoch's work stops and goes on, for every member | This instance's own swarm turns stop and go on. It stays a member, the others are told, and its consoles go back to the session they were in |
| `/swarm leave` | Not run: another member takes the lead first, or the epoch is voided | The instance is no member any more |
| `/swarm expel <member> confirm` | The member is removed for good. It is told so before its links close, and the epoch is over for it | |
| `/swarm void confirm` | The epoch ends for every member, at once | The same: any member's operator may |
| `/swarm off confirm` | The instance is away to the others until it is switched on again, and takes up where it was then | The same |

An epoch is over when its leader's intelligence declares the goal satisfied or broken (`swarm_send`, kind `declare`), when an operator voids it, and for one instance when it leaves or is removed. The leader's word closes the epoch's ledger first ([The ledger](#the-ledger)): the epoch is paused, and it ends once the members' ledgers are gathered and a majority holds the end. The intelligence then gets one closing turn in the epoch's session, to keep with `remember` what is worth keeping; the turn's row in the session keeps the epoch's goal and the words it ended with, whole (those words are 8 KiB at most). The OS itself writes the record of the epoch into the knowledge graph, an observation tagged `swarm-epoch`, and links it to what that turn kept ([KNOWLEDGE-GRAPH.md](../MULTI-GRAPH/KNOWLEDGE-GRAPH.md)). The record carries the first 500 bytes of the goal and the first 300 of the words, and a field it cuts says so and names the closing turn's row; where no closing turn ran on the instance, the record carries both whole. The epoch's session is closed, and every console goes back to the session it was in before. `/swarm dismiss` puts the epoch away. Its files stay where they are, and no epoch begins under its id again: a charter that names an epoch the machine put away is refused, and the machine that proposed it is told why.

## The ledger

An epoch has a ledger: its record, kept by every member, and the same at each of them once the epoch ended. Each member's swarm service keeps it in the ledger's database of its own machine ([The service](#the-service)), one collection an epoch, `epoch_<id>`. The members' databases read each other's journals on TCP 3348, database to database; the swarm's links and logs carry none of it.

- **A record is written once.** The collection is append-only: no record is changed or removed, and a correction is another record. Each member's database writes a stream of its own, each change numbered, chained to the one before by its hash and signed with the stream's key. A record's id begins with its stream's name, and no member writes into another's stream.
- **A stream is a member's by its own word.** The first record of a stream is its binding: the member's signature over the epoch, its number in the charter and the stream's name, made with the key of a start of its swarm service, which that machine's certificate vouches for. A reader checks it against the charter.
- **What the service writes.** The machine that formed the epoch writes the charter's record: the epoch's name, its goal and its members. Each service writes its own entries that changed the epoch, once they took effect: a version of the frame, a removal, a term.
- **Held and settled.** A member holds a record once its database says so to the others. A record is settled once a majority of the members hold it. The count is of the members the epoch has now: a record whose holders were removed since can fall back from settled to held.
- **A paused epoch's ledger takes no record.** Each member's service freezes its ledger while the epoch is paused, by `/swarm pause` at the leader as by the leader's close, and opens it when the epoch is resumed. `/swarm pause` at a member holds that instance's own swarm turns and freezes nothing.

**The end closes the ledger first.** When the leader's intelligence declares the end, the leader pauses the epoch. Every member's ledger is frozen under that pause: from then on a member tells the others what it held at that moment, and nothing it takes from them later. The leader's database goes on reading the others'. Once every member the leader hears is frozen under that pause and tells nothing the leader's database lacks, and those are a majority of the members, the leader writes the end, with the last record of every stream as its own database holds it. Each member that takes the end seals its ledger at exactly those records. What a member holds beyond them it sets aside: kept and listed by its database, and no part of the ledger. Sealed, the ledgers hold the same records at every member and show one digest, and take no record more.

- **The end is not written while a member that is heard has a ledger that is not gathered:** its ledger is not frozen under the pause, holds a record the leader's database could not take, or its database does not answer. After ten seconds the leader gives up. The epoch stays paused, and the service's log names the member. The leader's intelligence declares the end again, or its operator resumes the epoch.
- **A member that is not heard is not waited for.** When it is back it learns the end from the others, seals where they sealed, and sets aside the records it wrote that reached none of them.
- **A record a majority held is in the sealed ledger.** A member that told a record as held has it in what it froze with, the leader gathered a majority, and two majorities share a member.
- **An end that only its leader held closes nothing.** The members that take the lead find the epoch paused, and their leader resumes it or declares an end of its own. A machine seals once the end is final for it: when the lead passed in between, once a majority took the new leader's claim.
- **An operator's void seals nothing.** The ledgers are frozen as they are, each with what its member holds, and are not closed. A machine that left or was removed keeps its ledger frozen and is no part of the close.

**Limits.** A member that lost its ledger's directory counts with what it holds again: what it held before is forgotten. `/swarm promote confirm` can pass by an end a majority held, as it can pass by anything the leader before wrote; the ledgers that were sealed stay sealed, and the epoch that goes on is ended by `/swarm void confirm`. A ledger database that refuses a member's stream holds every close while that member is heard: the member is removed, or the epoch voided.

## What is kept, and where

| What | Where | In a backup |
|---|---|---|
| The switch | `/embra/state/swarm/settings` | yes |
| The machines this one was paired with | `/embra/state/swarm/known` | yes |
| The bound, the tools' setting, the memory setting (`/swarm enrich`), the judge, the session size (`/swarm roll`) | The configuration document, in the database | yes |
| The epoch's session, `epoch-<id>` | The database, like any session; `/sessions` marks it `[epoch]` | yes |
| The record an epoch leaves | The knowledge graph | yes |
| The charter, every member's log, and how far the leader's log is settled | `/embra/data/swarm`, the swarm service's own | no |
| The files of the ledger's database | `/embra/data/ledger`, the swarm service's user's own | no |

A machine that starts again is where it stood. The swarm service takes its epoch up from those files, with what its leader had settled when it stopped: who is a member, the frame, the epoch's end. Work the machine answered is not run again: its own log holds the answer. An epoch that was over there is over, and a machine that was removed is no member, whether or not another member is left to say so. What was settled in the last moment before a power cut may not be on the disk: the machine then learns it from another member, as it did the first time. With no member left to say it, `/swarm void confirm` ends the epoch on that instance.

The swarm service's files and the ledger's database's are in no snapshot, and a restore leaves them where they are ([UPDATES-AND-BACKUPS.md](UPDATES-AND-BACKUPS.md)). A member writes its log once, entry after entry: an earlier log brought back would have it write a second entry where the other members hold a first. Its members find the two histories when they meet, every member is shown them, and that machine writes nothing more in the epoch. The model's tools read neither directory: the intelligence reads an epoch with `swarm_status`.

## A machine whose swarm directory was lost

An epoch's files can be gone while the instance's sessions are not: an image built again whose DATA came back from the host script's backup, which leaves `swarm/` out ([UPDATES-AND-BACKUPS.md](UPDATES-AND-BACKUPS.md)), or the directory deleted. The brain names the epoch its open session goes on in to the swarm service; a service that holds nothing of that epoch says so, and `/swarm` and the page say that the epoch is not on this machine any more. `/swarm dismiss` lets it go: its sessions are closed with the word `lost`, and the record says what became of it.

Otherwise a member hands the machine the sealed charter back. A member's call to a machine in no epoch is refused, and once that machine has been unheard for five minutes, at the member and at every member the member hears, the member hands it the charter over a candidate's link. Any member hands it, the inviter or not, at intervals that double up to five minutes. A machine that was removed since is handed nothing, also one that accepted and had not joined yet. The machine takes the epoch back only when its brain names that epoch, nothing of the epoch is on the machine (an epoch put away there is never taken back), the charter holds, this machine accepted it, and the machine that hands it accepted it too. Anything else is dropped without an answer.

The machine then reads its own log back from the members before it writes. It sends no pulse, counts for no leader and runs no swarm turn. It is back once a member is heard, every other member greeted it or five seconds passed since the first was heard, its own log is on its disk as far as any member says it goes, and its state has reached the one its own last entry was written under; never on a wait alone. Then it writes the key of its start after its old entries, and its brain is handed the work it did not answer. Until then the epoch is not the machine's `current` one on the disk, so an older release that starts sees no epoch. While it reads, `/swarm dismiss` puts the epoch away; a machine that reaches nobody is freed so.

What is not taken back: an epoch whose every member lost its files; an epoch on an instance whose database came back from before the epoch began (its brain names no such epoch); an epoch on a member that runs a release without this. A copy of the machine (its identity on another disk) is handed nothing while the machine itself is heard. One case the machine cannot tell: its newest entry reached a member it does not reach, and no member it reaches knows of that entry. It writes after the wait, its members find two histories of it when they meet, and it writes nothing more in the epoch; the other members go on.

## The service

`embra-swarmd` is the program of the OS that takes connections and datagrams from other machines for the swarm. The brain stays on loopback and is its client; so is the web console, for the page's feed. Beside it runs the ledger's database, which takes connections from the ledger's databases of other machines.

- **embrad keeps it** while the switch is on, and while mDNS is, as it keeps the model server of the native models: it never waits for it, starts it again when it ends and when a switch or the machine's name changes, and leaves it alone after three ends before it answered, until a switch changes (`crates/embrad/src/swarm.rs`). Its failure stops neither the machine nor the conversation.
- **It runs without privilege**, as a user and a group no other program runs as (3346), with no environment.
- **Its identity** is two certificates `embra-trustd` mints for it at its start, under the machine's CA, for the service's token: its links', and its loopback's, for its own name under `localhost`. The service stops, and embrad starts it with new ones, when its links' certificate ends within thirty days, and when the machine's clock was set to a time that certificate is not good at (a hardware clock that ran ahead and was corrected while the OS runs).
- **Its ports**: the bus on UDP 3346, a multicast group a family, the links on TCP 3347, and a gRPC port on loopback, 50003, over TLS: the brain's, the web console's for the swarm's feed alone, and embrad's for the service's health alone; while mDNS is on, mDNS's on UDP 5353. The ledger's database beside it has two of its own: its replication port on TCP 3348, and its API on loopback, 8092.
- **The ledger's database** is a second instance of the database's program (`/usr/bin/wardsondb`), which embrad keeps beside the service while the swarm is on, and not for mDNS alone: started before the service, as the same user, with a directory of its own on DATA (`/embra/data/ledger`) and with an API key and two certificates embrad makes for each of its starts (`/run/embra/ledger`: a server's certificate for its two ports and a client's for the connections it makes, both for `wardsondb-ledger.localhost`). Its API is on loopback, and the service is its one client; its replication port is where another machine's ledger database reads its journals, and takes a caller that shows a certificate of a machine it was told of, and no other. embrad ends a database that answers a request without its key, and writes what it sees to `/run/embra/ledger-status`. Its log is `/embra/ephemeral/wardsondb-ledger.log`. It is another process than the knowledge graph's database, with other files: neither reads the other's.
- **Its log** is `/embra/ephemeral/embra-swarmd.log`: `system_logs` with the service `embra-swarmd`. It says when this instance's intelligence drafts the frame of an epoch it forms and when a forming ended without an epoch, with why; while an epoch goes on, the epoch's phase and term, its leader by name, the frame's version in effect, each record of the epoch's own, a member's link as it changes, and, as a warning, an entry that is not in effect with why. The work's own messages are not in it. `/status` and the web console's status strip say whether it runs for the swarm, and `/network` whether it answers for mDNS.

The protocol itself is a crate with no I/O, `crates/embra-swarm`: it is handed what arrived and the time, and hands back what is to be done. The service around it is `crates/embra-swarmd`, the brain's side `crates/embra-brain/src/swarm/`, the page `crates/embra-web-ui/src/swarm/`.

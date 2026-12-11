<!--
SPDX-FileCopyrightText: © 2026 Christopher Woods <Christopher.Woods@bristol.ac.uk>
SPDX-License-Identifier: CC0-1.0
-->

# Site Portal API Specification

**Status:** Normative for the `greatwestern` domain
**Audience:** Anyone connecting their site's portal to OpenPortal — the software
that runs a site's resources and owns its projects and their members
(e.g. Waldur).

---

## 0. What this document is

The `op-bridge` agent gives portal software an HTTP API. Most of that API is
about the portal *asking* OpenPortal to do something. This document specifies
the other direction: the requests OpenPortal sends **to** the portal, which the
portal must answer.

Those requests are how another portal — an *awarding portal* running its own
OpenPortal agents — creates and queries awards on your infrastructure. Between
them, the instructions in §4 let an awarding portal create an award on your
portal, ask what happened to it, and collect usage and storage reports, without
either side sharing a database or a credential. You implement as many of them as
you have answers for (§4.0).

This is deliberately a separate document from
[bridge-api.md](bridge-api.md). That one specifies the HTTP transport — how
requests are signed, what the endpoints are, how the bridge board works. This
one specifies the *contract*: which requests arrive, what each answer must
contain, and what the deadlines are. Read bridge-api.md first for the
mechanics; use this one when writing the handler.

| You want to know | Read |
|------------------|------|
| How to sign a request, what the endpoints are | [bridge-api.md](bridge-api.md) |
| What to return for `get_award`, and by when | this document |
| The exact JSON of `AwardDetails`, `UsageReport`, … | [json-types.md](json-types.md) |
| The instruction string grammar | [instruction-protocol.md](instruction-protocol.md) |
| Which error to raise, and what the caller does with it | this document, §3.3 |
| Doing it in Python | [python-api.md](python-api.md) |
| A worked implementation to read | [`python/examples/site_portal/`](../../python/examples/site_portal/) |
| A portal that already does all this in production | `waldur-mastermind`, `src/waldur_openportal/` (§7) |

---

## 1. The shape of a portal-to-portal exchange

Two portals, each with their own OpenPortal agents. Throughout this document
they are named after what they do:

* **`allocator`** — the *awarding portal*. Allocates awards, and wants them
  provisioned somewhere else; hence the name.
* **`site`** — the *site portal* (yours). Runs the resources, owns the projects
  and their members, and provisions what `allocator` asks for.

`site` advertises one or more **offerings**: named resources that `allocator` may
address. An offering is registered as `<resource>.<site>.<allocator>` —
`cluster1.site.allocator` reads "the resource `cluster1`, offered by `site`, to
`allocator`".

**Note the two forms are reversed.** You *register* `cluster1.site.allocator`,
and `allocator` *addresses* `allocator.site.cluster1` — a destination always
starts with the sender and ends with what is being addressed, while a
registration starts with the thing being offered. The middle element is your own
portal either way.

A request then flows:

```
 1.  allocator's portal software submits, through its own bridge:
         allocator.site.cluster1 create_award myaward1.allocator {…AwardDetails…}

 2.  allocator's own agent  ─────────►  site's agent
         (the destination's first hop is the sending portal itself;
          the last hop names the offering)

 3.  the site's agent recognises the offering and re-issues it
     to its own bridge, tagged with where it came from:
         site.<bridge>.cluster1 create_project myaward1.allocator {…}
         forwarded_for = allocator.site.cluster1

 4.  its bridge puts the Job on its board and signals your portal:
         GET <signal_url>?job_id=<uuid>

 5.  YOUR PORTAL: fetch the job, do the work, post the result.        ← §3

 6.  The result travels back the way it came, to allocator.
```

Everything above step 5 is handled by the agents. Steps 0 and 5 are yours.

### 1.1 Step 0: you must advertise offerings first

Until an offering exists, requests from `allocator` have nowhere to land — they are
held and only delivered once the offering is registered. On startup (and
whenever the set changes) call `POST /sync_offerings` with the complete list:

```json
["cluster1.site.allocator", "cluster2.site.allocator"]
```

`sync_offerings` is a *replace*, not a merge — anything absent is withdrawn.
Use `add_offerings` / `remove_offerings` for incremental changes, and
`get_offerings` to read the current set.

The middle element must be your own site's agent name, or the offering is
rejected.

### 1.2 Telling portal-to-portal requests apart

Two things distinguish an awarding portal's request from a local one:

**`forwarded_for`** carries the original destination, e.g.
`allocator.site.cluster1`. Its **first** element is the portal that asked; its
**last** element is the offering they came in through. This is the field to
authorise against — it is set by your own portal agent, not by the caller.

**Identifiers in a request name the awarding portal, not you.** An award made
by `allocator` arrives as `myaward1.allocator` — never rewritten into your namespace —
and its members as `alice.myaward1.allocator`. You will have your own identifier for
the project you create for it (§4.1.1), but that is yours to return, not
something to expect in an incoming request. Key your records on the full
identifier as sent: the same project name may exist under two different awarding
portals, and those are different projects.

A locally-originated request has `forwarded_for` absent or naming only your own
portal.

### 1.3 The offering says *which resource*, and scopes everything

An offering is a **virtual agent** on your portal: a name the awarding portal
addresses directly, standing for one resource you run. `site` might offer
`cluster1` and `cluster2`, and `allocator` addresses them as
`allocator.site.cluster1` and `allocator.site.cluster2`.

It is easy to read the offering as an access-control list — a set of names to
check a request against — and that reading will produce a portal that answers
the wrong questions. **The offering is part of what is being asked, not a
permission to ask it.**

`create_award` sent to `allocator.site.cluster1` is a request to *attach this
award to a project on `cluster1`*. Usually that means creating a project for it,
but you are free to attach it to one that already exists. The `template` in the
`AwardDetails` is interpreted in the context of that resource — in Waldur it
selects the organisation, the default offerings and the billing a project is
created with, all of which belong to the resource — so the same template name may
be offered on one and not another. Either way the project you attach is on that
resource, and the identifier you return in the mapping (§4.1.1) names it.

Three consequences:

* **Key your records on `(offering, project_id)`.** `myaward1.allocator` on
  `cluster1` and `myaward1.allocator` on `cluster2` are two different awards
  for two different resources. The reference implementation keys its own records
  exactly this way.
* **Scope every answer by the offering the request came through.** `get_awards`
  through `cluster1` means "what does `allocator` have *on `cluster1`*".
* **A question about a project that is not on this resource is not an error.**
  An awarding portal sweeping every offering it knows about will ask each one
  about each award. The offering that holds nothing answers with an **empty
  report**, not a failure — see §4.3.

Read the offering from `forwarded_for`'s last element, falling back to the
job's own destination (`site.<bridge>.cluster1`) which ends the same way for
a locally-originated request.

Worked through, with `allocator` holding two awards on `site`:

| `allocator` sends | on | `site` creates | and returns |
|---|---|---|---|
| `create_award myaward1.allocator` to `allocator.site.cluster1` | `cluster1` | `myproject1.site` | `myaward1.allocator:myproject1.site` |
| `create_award myaward2.allocator` to `allocator.site.cluster2` | `cluster2` | `myproject2.site` | `myaward2.allocator:myproject2.site` |

`get_usage_report myaward1.allocator` through `cluster1` answers with the usage of
`myproject1.site`, translated into `allocator`'s namespace. The same request
through `cluster2` answers with an **empty** report: `myaward1.allocator` is not on
`cluster2`. Nothing is wrong — it is simply not there.

---

## 2. The `*_award` vocabulary

Awarding portals speak of awards; the wire vocabulary grew up around projects.
Both spellings are accepted, and each `*_award` form is an exact synonym of the
corresponding `*_project` form — same instruction, same arguments, same result:

| Award spelling | Canonical spelling |
|----------------|--------------------|
| `create_award` | `create_project` |
| `update_award` | `update_project` |
| `remove_award` | `remove_project` |
| `get_award` | *(no project equivalent — returns `AwardDetails`)* |
| `get_awards` / `list_awards` | *(no project equivalent)* |

You may receive **either** spelling. Today an agent that sends `create_award`
produces the same `create_project` instruction internally, and that canonical
form is what appears in the `command` field of the Job you fetch. The wire
vocabulary is moving to the `*_award` spellings before 1.0, so **key your
dispatch on both names** and route each pair to one handler: a table keyed only
on the `*_project` forms will start answering "unsupported command" the day the
agents change, and one keyed only on the `*_award` forms does not work today.

Do not read the `*_project` spellings too literally. `create_project` asks you
to *attach* an award to a project — usually by creating one, but attaching it to
a project that already exists is equally valid — and `remove_project` asks you
to *detach* one, leaving the project entirely intact. §4.1.1 and §4.1.2 cover
each.

---

## 3. The request/response cycle

### 3.1 Receiving

The bridge calls `GET <signal_url>?job_id=<uuid>` as each job arrives. On that
signal, fetch the job with `POST /fetch_job` (body: the bare JSON UUID string),
or fetch everything outstanding with `GET /fetch_jobs`.

Configure `signal_url` at `op-bridge init --signal-url …`. If it is unset the
bridge logs a warning and the job simply waits to be polled — workable for
development, but see the deadline in §3.4.

The signal endpoint carries no credential of its own. The job id is what
authorises the call: it is a random UUID known only to the bridge and to you, so
a signal naming an id the bridge does not have is not a request you should act
on. The reference implementation answers an unknown id with `403 Forbidden` and
treats the id as the shared secret it is — do the same rather than leaving the
endpoint open to anything that can reach it.

Signals repeat. The same job id can arrive more than once (a retried signal
racing a `/fetch_jobs` sweep is the common case), so key your own record of the
job on its id and drop the duplicate rather than running the work twice — see
§3.5.

A fetched job looks like:

```json
{
  "id":            "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
  "created":       1700000000,
  "changed":       1700000005,
  "expires":       1700000120,
  "version":       2,
  "command":       "site.bridge.cluster1 get_award myaward1.allocator",
  "state":         "Pending",
  "result":        null,
  "result_type":   null,
  "forwarded_for": "allocator.site.cluster1"
}
```

`state` is capitalised on the wire — `Created`, `Pending`, `Running`,
`Complete`, `Error`, `Duplicate`. Python lower-cases it for display, so
`str(job.state)` is `"pending"` while the JSON says `"Pending"`; compare with
`job.state == "pending"` and let the binding handle it.

`command` is the destination path followed by the instruction. Parse the
instruction rather than the whole string: in Python, `job.instruction.command`
gives the verb (`get_award`) and `job.instruction.arguments` the argument list
(`["myaward1.allocator"]`).

### 3.2 Responding

Post the whole job back, with `state` set to `complete` and the result filled
in, to `POST /send_result`. The bridge matches it to the board by `id`, so the
`id` must be unchanged and the `version` must be higher than the one you
fetched.

In Python, `job.completed(value)` does all of that — it sets the state, bumps
the version, serialises the value and stamps `result_type` from the value's
type. Pass a real `openportal` object (`ProjectMapping`, `AwardDetails`,
`ProjectUsageReport`, …), not a dict: the type is what selects the
`result_type`, and the awarding portal deserialises against it.

Note the double encoding: `result` is a JSON **string containing JSON**. A
`ProjectMapping` result appears on the wire as:

```json
"state": "Complete",
"result": "\"myaward1.allocator:myproject1.site\"",
"result_type": "ProjectMapping"
```

A failure is not double-encoded — the message is carried as-is, and
`result_type` names the failure rather than a type:

```json
"state": "Error",
"result": "ManagedProjectPendingError: awaiting approval",
"result_type": "Error",
"error": {"kind": "award_pending", "message": "ManagedProjectPendingError: awaiting approval"}
```

`error` is the same failure with a machine-readable `kind` beside the prose.
Read it if you can — it is what the sending agent decided, rather than something
recovered from text — and fall back to `result` when it is absent, which means
the far side predates it.

### 3.3 Failing, and saying *why*

Return a failure as a completed exchange, not by staying silent: set the state
to `error` with a message (`job.errored(...)` in Python) and post it. Silence is
the one thing to avoid — it turns a clear failure into a timeout for whoever is
waiting.

For half the contract, failing *is* the answer. An award that needs human
approval, an award whose template you do not offer, an award whose allocation
exceeds what you will grant or is denominated in a unit you have not agreed a
conversion for — none of these have a `ProjectMapping` to return (§4.1), and all
of them are ordinary outcomes rather than faults. So the error carries the
meaning, and the awarding portal acts on it.

#### The error classes

The convention is a **typed error carried in the message**: the class name, a
colon and a space, then the human-readable detail.

```
ManagedProjectPendingError: awaiting approval by a site administrator
```

Your message is wrapped once more on its way back — the portal agent turns it
into `RuntimeError{…}` — so the awarding portal sees:

```
RuntimeError{ManagedProjectPendingError: awaiting approval by a site administrator}
```

The `openportal` Python module defines this hierarchy, raises the right class
when a job comes back in error, and encodes it again when you fail one. Use the
classes rather than hand-writing the prefix; the string form is specified here
so that non-Python portals can produce and read it too.

Inside the agent network the class is also carried as a structured `kind` on the
job — `award_pending`, `award_rejected` — so the agents in between do not have
to read prose to route a failure. You do not have to produce that yourself: the
bridge derives it from the class name you send, which is why sending the
specified spelling matters. `job.error_kind` reads it back, and
[json-types.md](json-types.md) lists the kinds.

| Class | Base | Meaning to the caller |
|-------|------|-----------------------|
| `OpenPortalError` | `OSError` | Base of the hierarchy. Catch this to catch everything. |
| `OpenPortalOtherError` | `OpenPortalError` | An unexpected failure with no more specific class. What an unrecognised message decodes to. |
| `OpenPortalUnsupportedCommandError` | `OpenPortalError` | The instruction is not implemented here. Distinguishes "I don't do that" from "that went wrong". |
| `ManagedProjectPermissionError` | `OpenPortalError` | Base for the two award-decision outcomes below. |
| `ManagedProjectPendingError` | `ManagedProjectPermissionError` | **Not yet — ask again.** The request was understood and accepted, and is waiting on something (typically human approval). Not a fault. |
| `ManagedProjectRejectedError` | `ManagedProjectPermissionError` | **No.** The request was refused, and re-sending it unchanged will be refused again. |

#### Pending and rejected are treated very differently

This distinction is the reason the taxonomy exists, so it is worth being precise
about what the awarding portal does with each.

**`ManagedProjectPendingError` is benign and expected.** `waldur-mastermind`
logs it at debug, skips that synchronisation cycle, and tries again later
(`tasks.py`, `sync_remote_allocation_usage` and friends). The award stays
healthy in its records. An award parked awaiting approval for a week produces
this error on every cycle for a week, and nothing is wrong. Raise it whenever
the honest answer is "come back later" — and expect to be taken at your word.

**`ManagedProjectRejectedError` is terminal.** The awarding portal records the
award as errored, marks its allocation erred, and writes an audit entry
(`remote_project_service.py`, `record_award_rejected`). It stops treating the
award as workable. Raise it when re-asking cannot help: an unknown template, a
missing entitlement key, an end date already in the past, an allocation above
what you will ever grant, no allocation at all, or one in units the two of you
have never agreed a factor between.

Getting these the wrong way round is costly in both directions. A rejection
where you meant "pending" strands an award that only needed approving. A pending
where you meant "rejected" leaves the awarding portal retrying forever against a
decision that will never change.

### 3.4 Deadlines

**Jobs expire two minutes after creation.** After that the awarding portal
receives `ExpirationError{}` and your late result is discarded.

That is the outer limit, and it is not the one that will bite you. The awarding
portal has its own, shorter patience: `waldur-mastermind` abandons a request
after **30 seconds** and raises a timeout locally, long before the job expires
(`remoteclient.py`, `RemoteOpenPortalClient.run`). A result you post at 45
seconds is still accepted by the bridge and still travels back, but the caller
has already stopped waiting for it.

**Budget 30 seconds, not 90.** If you cannot answer in that window — a report
that takes minutes to compute — answer immediately from whatever you have
cached and compute out of band. The next request will collect the fresh figure,
and because callers retry (§3.5) there will be a next request.

Consequences worth designing around:

* **Poll frequently** if you rely on `/fetch_jobs` rather than `signal_url`. A
  60-second poll interval leaves no margin.
* **Your `signal_url` endpoint should return quickly** — 2xx as soon as the job
  is queued internally, not after it has been processed. The bridge retries a
  failed signal 5 times at 2-second intervals and then *removes the job from
  the board and errors it*, so a slow or flapping signal endpoint fails
  requests outright.

The reference implementation does exactly this: the signal handler records the
job and hands it to a Celery worker, then returns 200 immediately
(`api.py`, `fetch_job`). The work — and the answer — happens in the worker.

### 3.5 Everything is retried, so make everything idempotent

This is the single most important property to design for, and the one most
easily missed: **the awarding portal re-sends requests it has already sent
successfully.**

`waldur-mastermind` re-issues `create_award` on every synchronisation cycle for
every award it believes exists — the code comment reads "add it again just to be
sure" (`remotebackend.py`, `check_added_allocation`). It is not asking you to
create a second project. It is re-asserting the award's current state and
expecting you to reconcile. Alongside that, a periodic sweep
(`refresh_remote_projects`) re-reads awards in case a notification was missed.

What follows from this:

* **`create_award` for an award you already hold is normal traffic, not an
  error.** Look it up by identifier, merge the supplied details into what you
  have, and return the same mapping you returned last time. The reference
  implementation keys on `(destination, project_id)` and does a
  get-or-create.
* **`update_award` for an award you have never seen is also normal.** The
  reference implementation treats it as a create — it builds the award and
  routes it through its approval path rather than failing.
* **Failing a request is cheap.** A request you reject or cannot answer today
  will be asked again on the next cycle. Missing one is not a lost update, so
  prefer a clean, honest failure over a guess.
* **Duplicate deliveries of the *same* job must not do the work twice.** Record
  the job id and skip a job you have already run (`api.py` does a get-or-create
  on the id and only dispatches a job still in `pending`).

Retrying applies to your answers too: post the result, and if the post itself
fails, post it again. The reference implementation retries `send_result` five
times at one-second intervals before giving up.

---

## 4. The contract

For each instruction the portal may receive: the arguments it carries, and what
a successful result must contain. Types are as specified in
[json-types.md](json-types.md).

### 4.0 You may implement as much or as little of this as you need

This section is a menu, not a checklist. A connected portal implements the
instructions it has something to say about and declines the rest — there is no
minimum set, and no instruction whose absence stops the others from working.
`waldur-mastermind`, the reference implementation, does not implement every
entry below.

What matters is that you decline *clearly*. An instruction you do not implement
should come back as `OpenPortalUnsupportedCommandError` (§3.3), so the caller
can tell "this portal doesn't do that" apart from "that portal is broken". The
reference implementation raises a plain `Unknown command <name>` for anything
its dispatcher does not recognise (`tasks.py`, `run_job`), and callers sniff for
that text — so either form is understood in practice, and the typed class is the
better one to send.

Decline; never ignore. An unimplemented instruction that goes unanswered is
indistinguishable from an outage until the job expires (§3.4).

Which instructions you *will* be sent depends on what the awarding portal wants
from you. If it only ever creates awards and collects usage figures, that is all
you need to answer.

### 4.1 Awards

| Instruction | Arguments | Must return | Wire form |
|-------------|-----------|-------------|-----------|
| `create_project` / `create_award` | `<project_id> <AwardDetails JSON>` | `ProjectMapping` | `"myaward1.allocator:myproject1.site"` |
| `update_project` / `update_award` | `<project_id> <AwardDetails JSON>` | `ProjectMapping` | `"myaward1.allocator:myproject1.site"` |
| `remove_project` / `remove_award` | `<project_id>` | `ProjectMapping` | `"myaward1.allocator:myproject1.site"` |
| `get_project` | `<project_id>` | `AwardDetails` | object |
| `get_award` | `<project_id>` | `AwardDetails` | object |
| `get_awards` / `list_awards` | `<portal_id>` | `Vec<AwardDetails>` | array of objects |
| `get_projects` | `<portal_id>` | `Vec<ProjectMapping>` | array of **strings** |
| `get_project_mapping` | `<project_id>` | `ProjectMapping` | `"myaward1.allocator:myproject1.site"` |

Notes:

* **`ProjectMapping`** is `<their project id>:<your project id>` — a string,
  not an object, and the most important thing you return. See §4.1.1.
#### 4.1.1 The mapping is where the two sides agree what to call a thing

The awarding portal knows the award as `myaward1.allocator`. You create something
for it and know that as, say, `myproject1.site`. Neither side can guess the other's
name, and until they have been exchanged there is no way to say "that award" and
"that project" and mean the same object.

The `ProjectMapping` you return is that exchange. **Its second half is your own
`ProjectIdentifier` for the award** — a full `<project>.<your-portal>`
identifier in your namespace, naming the project you created *on the resource
the award came in through* (§1.3), not a bare group name:

```
myaward1.allocator:myproject1.site
```

Once you have returned it, the award ID and the project ID are two names for one
thing at this interface, and both sides hold the pair.

**Deciding it is part of attaching.** You cannot answer with a mapping before
the award is attached to a project, which is exactly why an award still awaiting
approval answers with `ManagedProjectPendingError` instead (§3.3) — there is no
honest identifier to put in the second half yet.

**One project holds at most one award at a time.** The relationship is
one-to-one while it lasts, so do not return the same project identifier for two
different awards. You may *move* an award to a different project whenever your
own records say so: return the new identifier in the mapping and the allocator
picks it up on its next request, which frees the previous project to be attached
to something else.

**This is also the join for everything else.** Your accounting records usage
against `myproject1.site` and has never heard of `myaward1.allocator`; the awarding
portal asks `get_usage_report myaward1.allocator` and has never heard of
`myproject1.site`. The mapping is what lets you answer. In practice: build the
report against your own identifier, because that is the namespace the figures
were recorded in, and then translate it — in Python,
`report.remap_project(their_id)` rewrites the project and rebuilds every
`UserIdentifier` with it, so `alice.myproject1.site` becomes `alice.myaward1.allocator`
while the member's email stays as it is.

**The rules on the identifier you return.** Its project component — the part
before the `.` — is one component of a `ProjectIdentifier`, so it must be:

| | |
|---|---|
| Characters | `A-Z`, `a-z`, `0-9`, `_`, `-` |
| Must not start with | `-` |
| Length | 1 to 64 characters |

and its portal component must be your own portal's name. Within that the project
component must uniquely identify the project on your site.

The mapping as a whole is validated as a *mapping target*, which is why the `.`
separating the two halves is permitted at all; a leading or trailing `.`, or
`..`, is not. A portal with no identifier scheme of its own may reuse the
incoming project name, but qualify it with your own portal so the mapping still
says something.

A practical note for anyone building the operator-facing side of this: ask for
the project component alone and add the portal yourself. It is the one part of
the identifier a human cannot usefully vary and can easily mistype, and an
identifier naming another portal's namespace is not a claim you can make. The
example does this — see its `approve` endpoint.

* **A mapping is returned only on success.** `create_award` and `update_award`
  answer with a mapping when the award is in place; when it is not, they answer
  with an *error*, and that error is how the outcome is reported. This is not an
  edge case — a portal that queues awards for human approval has no local
  project, and therefore no local group to name, until someone approves it.
  There is nothing truthful it could put in a mapping. See §3.3 for which error
  to raise; `ManagedProjectPendingError` is the one that means "not yet, ask me
  again".
* **`remove_award` answers with `<project_id>:None`.** The award is no longer
  attached to anything, so there is no project of yours left to name; the literal
  string `None` fills the slot. The same form appears in `get_projects` for an
  award that has no project yet because nobody has approved it. What removal
  does and does not end is §4.1.2.
* **`update_*` carries the whole of `AwardDetails`.** An awarding portal sends
  every field it holds on every update, repeating what has not changed — merging
  a partial update against held state proved more trouble than it was worth on
  both sides. So `template` and `allocation` are present on an update exactly as
  on a create, and a receiver is entitled to refuse one that omits them.

  `members` and `allowed_domains` replace what you hold wholesale rather than
  adding to it — both are sets the awarding portal owns, so an update naming
  fewer entries means fewer, and a member absent from an update has been
  removed. An `allowed_domains` of `[]` permits nobody, and is distinct from
  omitting the field.

  `spend_profile` is replaced wholesale too, and `[]` removes it. Under a legacy
  partial update (below) an absent `spend_profile` keeps the one you hold,
  which is why removal is spelled `[]` rather than by leaving the field out.

  Older senders may still deliver a partial update, in which case absent fields
  keep their current values. Do not rely on that: it is being retired, and an
  absent field is far more likely to be a caller that has not been updated than
  a deliberate "leave this alone".
* **`get_projects` returns mappings, `get_awards` returns details.** They are
  easy to confuse and the return types are different shapes.
* `get_project` is retained for compatibility; new callers use `get_award`.

The `AwardDetails` object is specified in full in
[json-types.md §ProjectDetails](json-types.md). Two fields are load-bearing for
portal-to-portal work:

* **`template`** names the kind of thing being asked for, and `key` may be
  required to prove entitlement to it. **The awarding portal must always name
  one**, on an update as much as on a create. Reject an award whose template you
  do not offer, with a clear error, rather than provisioning a default — and
  reject one that names no template at all, rather than choosing for the caller.

* **`allocation`** is how much has been awarded, and in whose units — see
  [§4.3](#which-unit-are-the-figures-in) for what that obliges you to do with it.
  **An award with no allocation is not an award**: there is no quantity to
  provision against and no unit for any usage you later report, so refuse it
  rather than accepting something you cannot honour or account for. So too an
  allocation of zero, and one in units you have no agreed conversion for.
* **`membership_control`** states whether *you* may change membership or roles
  independently of the awarding portal: `open` (default when absent),
  `members_only`, `roles_only`, `locked`. Honour it — the awarding portal is
  entitled to assume you do.
* **`spend_profile`**, when present, sets the controls on spending over each
  period of the award: from each entry's date, an optional `minimum` (the least
  that should be spent), an optional `maximum` (a cap), both, or neither - such
  as `[{"from": "2027-01-01", "minimum": "100 NHR", "maximum": "100 NHR"},
  {"from": "2027-04-01", "maximum": "300 NHR"}, {"from": "2027-07-01"}]`. Each
  entry applies until the next entry's date and the last until `end_date`.
  **Each entry describes only its own period: nothing carries over.** A control
  an entry leaves out does not apply in its period, so in the example the
  second quarter has a cap and no minimum, and the entry with neither means no
  controls from July. OpenPortal carries the profile and does not interpret it:
  what a shortfall means, whether a cap is a hard stop, and how you enforce
  either, is between you and the awarding portal. Keep it with the award so
  `get_award` hands it back, whether or not you act on it. Claim
  `award_spend_minimums` and `award_spend_maximums` (§4.4) only for what you
  do act on. The full rules are in [json-types.md](json-types.md).


#### 4.1.2 `remove_award` disconnects an award; it does not delete a project

`remove_award` is the counterpart of `create_award`, and it mirrors it exactly:
`create_award` asks you to *attach* an award to a project, and `remove_award`
asks you to *detach* it. Neither is about the existence of the project.

**The project survives, and so does everything in it.** Accounts, files,
membership, the project's own identity: none of it is affected. If your
implementation of `remove_award` deletes a project, it is wrong — the reference
implementation is explicit about this, and its handler deletes only the link
record (`board.py`, `remove_award`: "This will delete the ManagedProject, but
will not delete the project itself - this just severs the link"). A site that
wants to wind a project down does so through its own processes, on its own
schedule, for its own reasons.

What removal ends is the project's ability to **bill usage against that award**.

##### Which award a day is billed to

Billing is per day, and the convention — what both implementations do, and what
an awarding portal will assume unless you have agreed otherwise with it — is:

> A project's usage on a given day is billed to the award it was **last attached
> to on that day**.

It is a convention rather than a rule the protocol enforces: how a site divides a
day's usage between two awards is its own accounting decision, and nothing on the
wire checks it. It is a good convention, though, and departing from it means both
portals' figures disagree with nothing to flag it — so depart from it knowingly,
and only by agreement. Each clause carries weight:

* **"last attached"** — if the attachment changed during a day, the later
  attachment takes the *whole* day, not the part of it after the handover. So if
  `myaward1` is attached to `myproject1`, is removed later the same day, and
  `myaward2` is then attached, the whole of that day's usage for `myproject1` is
  billed to `myaward2`. A day is indivisible: usage is accounted daily, and
  splitting one would need per-hour attribution that neither side keeps.
* **"on that day"** — an award detached *during* a day was attached during it,
  so it keeps that day. It stops being billed from the following day. This is
  why removal takes effect **at most the day after** it happens: exactly the day
  after if nothing replaces the award, and the same day if something does.
* **A project attached to nothing is billed to nothing.** From the first *whole*
  day on which a project has no award attached, its usage appears in no report
  at the awarding portal. The usage is still real and still yours; there is
  simply no award for it to be attributed to.

##### What this requires of a site portal

Three consequences, and the first is the one that costs data if you get it
wrong.

* **Removal must not make the award's accrued usage unreportable.** The award
  still owns every day up to and including its last attached day, and the
  allocator has not necessarily collected those days yet — the final ones are
  usually the *least* likely to have been collected. So keep the record and keep
  the figures.

  Deleting them has a failure mode worse than an error. A `get_usage_report` for
  an award you have erased returns an **empty** report, and an empty report is
  vacuously `is_complete` (§4.3) — so you would be telling the allocator that
  nothing was ever used and that the figure is final. The last days of every
  removed award would silently disappear. If you cannot report a removed award's
  usage, fail the request rather than answering empty.

* **A day's attribution is not settled until the day is over.** Attaching an
  award this afternoon changes who owns this morning. This is a second, separate
  reason not to infer `is_complete` from the calendar (§4.3), and a reason a day
  whose attachment changed has to be re-reported to *both* awards — the one
  that lost it needs to see it go.

* **Store usage against your own project, not against the award.** Which award
  owns a day is derived from the attachment history when a report is built. Filing
  usage under "the currently attached award" as it arrives makes re-attribution
  impossible, because the record of what the day belonged to has been overwritten
  by the answer.

##### Re-attaching

An award you have detached may be attached again — to the same project or to a
different one — and an allocator that still holds the award will keep sending
`create_award` for it every cycle (§3.5). Treat that as a fresh attach request:
it is a decision for whoever approves awards, not something to resurrect
automatically. Answering `ManagedProjectPendingError` in the meantime is correct,
because nothing is wrong and the award may well be attached again;
`ManagedProjectRejectedError` would tell the allocator to give up on an award
that is merely waiting.

Keep the earlier attachment periods when you do. An award's history is a *list*
of periods, not a single "attached since" date, and each period owns its own
days. Collapsing them loses the days before the latest attachment — which are
exactly the days already reported and billed.

#### 4.1.3 What happens to your `get_award` reply

`get_award` returns the whole `AwardDetails`, but the awarding portal does not
take every field from it. **OpenPortal does not decide which**: it carries the
reply, and what the awarding portal does with each field is that portal's
business. What follows is what the reference implementation, `waldur-mastermind`,
does with it, so you can tell which fields are worth filling in. Another
awarding portal may differ.

The rule of thumb, for any awarding portal: **echo what you were sent, and
change only the fields that are yours to say something about.**

| Field | What `waldur-mastermind` does with it | So a site should |
|-------|---------------------------------------|------------------|
| `project_link` | Copies it into its record of the project on your site, on every `get_award`, and shows it as the "Project page" link | Return **your** page for the project, so the award team can navigate to it. See below |
| `allocation` | Compares it with the allocation it sent. If they differ, it keeps telling you to set its value, re-sending the award until you report that value back | Return the allocation actually set for the award at your site - an absolute amount in the award's unit (§4.3), ideally exactly what was sent (`1000 GPUHR` for `1000 GPUHR`). It is not usage: what has been consumed goes in the usage reports |
| `members` | Takes it as the award's membership | Return the live membership, with roles in the awarding portal's spelling (§4.2) |
| `notes` | Merges new notes into the award's append-only notes | Add a note to leave a message for the award team - why an award is pending, say |
| `start_date`, `end_date`, `template`, `key`, `earliest_approve`, `membership_control`, `allowed_domains` | Keeps its own values: the awarding portal decides these | Echo them unchanged |

Remaining time is not something a site sends. The awarding portal works it out
from the dates, the allocation and the usage reports you return (§4.3).

**`project_link` is your page, and only you set it.** It is the link to the
project's page on the *site* portal, whichever direction the details travel:
you return it in `get_award`, and the awarding portal keeps it and shows it. Do
not confuse it with `award`, whose `url` is the award's page on the *awarding*
portal, or with the other links the awarding portal sets (`call`, `renewal`):
those you echo.

**`allocation` is a setting, not a balance.** The awarding portal sends an
absolute amount; you report back the amount actually set. A difference is read
as "not yet applied", and corrected by sending the award again - so a site that
reported its remaining balance here, rather than the allocation it set, would
be told to change it on every cycle.

> The `waldur-mastermind` behaviour above comes from its
> `remote_project_service.py`, `models.py` and `award_pace.py`. It describes
> that implementation, not the contract. A field it does not list - such as
> `spend_profile` - follows the rule of thumb: echo it.

### 4.2 Members

| Instruction | Arguments | Must return |
|-------------|-----------|-------------|
| `get_users` | `<project_id>` | `Vec<UserMapping>` |

A `UserMapping` is `<user_id>:<local_user>:<local_group>`, e.g.
`alice.myaward1.allocator:alice@example.ac.uk:myaward1.allocator`.

"Local" here means local to the portal that **answers**: `local_user` and
`local_group` are its names for the member and the project, and `user_id` is the
member's identifier in the namespace of the portal that asked.

At the portal layer the member's **email address is the `local_user`** — a
portal has no Unix accounts to name, and the email is the portal-level
equivalent. This is supported explicitly: `local_user` accepts either a Unix
account name or an email address, and a value containing `@` is recognised as
an address and validated as one.

The address grammar is narrower than RFC 5321 allows — local part from
`A-Za-z0-9._+-`, then a hostname of at least two labels — because the same
field carries Unix account names elsewhere in the network. Quoted local parts
and the rarely-used `!#$%&'*/=?^`{|}~` characters are rejected. A mapping is
rejected outright if the address does not fit, so if you hold exotic addresses,
substitute a sanitised form rather than letting the whole `get_users` response
fail.

`local_group` is **not** widened this way — it names a Unix group elsewhere in
the network, so it must stay within `A-Za-z0-9._-` (no leading `-`, no leading
or trailing `.`, no `..`). Reusing the project identifier, as above, is the
convention.

Returning an empty array is a valid answer for a project with no members.

**In practice members travel with the award, not through `get_users`.**
`waldur-mastermind` is one of the portals that does not implement `get_users`
(§4.0) — a request for it comes back as an unsupported command. What it does
instead is fold the live project membership into the `AwardDetails.members` it
returns from `get_award` (`board.py`, `get_award`), mapping each local role back
to the awarding portal's spelling.

So populate `AwardDetails.members` whether or not you implement `get_users`:
that is the route callers actually read today.

#### Usernames are yours to choose, and must be unique within a project

The username in `alice.myaward1.allocator` - the part before the first `.` - is
chosen by the site. How is your own business: OpenPortal neither assigns nor
checks usernames. What the contract needs is only that **a username is unique
within a project**, so that `username.project.portal` names exactly one person
and there is a one-to-one mapping between it and the member's email address
for that project. The same person on several projects has several identifiers,
one per project, all mapping to the same email.

Most sites get this by making usernames unique across the whole site, which
also means a person keeps one username everywhere. The example portals do this:
the first `alice@...` they see is `alice`, the next `alice@...`, from another
institution, is `alice_1`, and so on, kept in a small table so the answer never
changes (`store.username_for` in Python, `Store.usernameFor` in Java). Deriving
the name from the address alone is **not** enough: `alice@ed.ac.uk` and
`alice@cam.ac.uk` would collide, and one of them would lose their mapping.

**What the awarding portal does with these mappings.** It records them and can
show them, so both sides can see who is who; it does not translate with them.
Every request it sends names its own award, and every figure you return is
already in its terms (§4.1.1, §4.3). `waldur-mastermind` does not use the
`users` map of a usage report.

### 4.3 Usage and storage reports

| Instruction | Arguments | Must return |
|-------------|-----------|-------------|
| `get_usage_report` | `<project_id> <DateRange>` | `ProjectUsageReport` |
| `get_usage_reports` | `<portal_id> <DateRange>` | `UsageReport` |
| `get_storage_report` | `<project_id> <DateRange>` | `ProjectStorageReport` |
| `get_storage_reports` | `<portal_id> <DateRange>` | `StorageReport` |

The `<DateRange>` argument is either an explicit range or one of the keywords
`today`, `yesterday`, `this_week`, `last_week`, `this_month`, `last_month`,
`this_year`, `last_year`. It defaults to `this_week` when omitted.

* **Usage reports are per-day.** A `ProjectUsageReport` holds `reports` keyed by
  date, plus a `users` map from `UserIdentifier` to local username. The
  portal-level `UsageReport` wraps per-project reports keyed by project.
* **Report against the identifier you were asked about**, not your own. The
  request names the awarding portal's project, so the answer must too — even
  though your figures are recorded against your own. §4.1.1 covers the
  translation.
* **Storage reports are point-in-time.** The top-level fields of a
  `ProjectStorageReport` are the *latest* snapshot; `daily_reports` holds older
  ones, at most one per date. The date range therefore selects history, not the
  current figure.
* **Usage and storage are independent requests.** They are issued separately, by
  separate scheduled tasks, in no particular order
  (`sync_remote_allocation_usage` and `sync_remote_allocation_storage` in
  `tasks.py`). Neither waits for the other and neither is abandoned because the
  other failed. A portal that serves usage but not storage is a coherent
  position: answer `get_usage_report` properly and let `get_storage_report`
  fail, and the usage figures still arrive.
* **Empty still beats absent.** Where you genuinely have no storage to report,
  an empty `ProjectStorageReport` says "nothing here" and an error says
  "something is broken". The first is the truth and it is what a caller can act
  on — but since the two requests are independent, choosing the error costs you
  only the storage figures.
* **A project that is not on this resource reports empty.** A request for a
  project whose award was created through a *different* offering is a fair
  question with the answer "nothing was used here" (§1.3). Answer it with an
  empty report. An awarding portal may ask every offering it knows about which
  ones hold a given award, and failing the ones that do not would break that
  sweep for no reason.

#### Which unit are the figures in?

The awarding portal's, and they are almost certainly not yours.

An award's `allocation` (§4.1) carries a size and a unit — `5000 GPUHR` — and the
awarding portal chose that unit. Your own accounting uses whatever unit your site
counts in. The two of you **agree a factor between them, once, out of band**, and
everything follows from it:

```
      N allocator units awarded    ─────►    M site units to spend at the site
      X site units used            ─────►    Y allocator units reported back
```

A figure in a `ProjectUsageReport` is a bare number. Nothing in it says whether
50 is 50 of your units or 50 of theirs, so **a site that reports its own figures
unconverted is not reporting slightly differently — it is reporting a different
quantity under the same name**, and both sides will have exchanged a perfectly
well-formed report. Converting on the way out is the same kind of act as
remapping the identifiers (§4.1.1), and belongs in the same place: build the
report from what you recorded, then translate it into what the caller
understands.

**The units are names on numbers, and less literal than they look.** An awarding
portal that allocates in "GPU hours" may be handing out a credit unit rather than
time on a particular card. A site that accounts in "node hours" may run
heterogeneous clusters, measure a scheduler billing unit underneath, and present
a hypothetical node-hour equivalent to its users. Both are fine, and neither is
the other's business: the contract needs two named units and one agreed factor.
How a site gets from its own unit down to real cores, GPUs and memory is its
internal accounting, and `breakdown` is where per-component figures go if they
are wanted at all.

`Allocation` canonicalises the spellings it knows — `NHR`, `CPUHR`, `COREHR`,
`GPUHR`, `GBHR`, `BHR`, so "5000 GPU hours" and `5000 GPUHR` are one thing — and
passes anything else through unchanged, which is what lets a pair of portals
agree a unit of their own. Nothing here requires the unit to be a duration; an
allocation denominated in money or cloud credits works the same way.

**A report says which unit it is in.** A `ProjectUsageReport` carries a
`usage_unit` - `{"name": "GPUHR", "counts_per_unit": 3600}` - and every figure in
it is a count of that unit: 50 GPU hours is 180000 counts, £3.20 is 3200000
counts of `GBP` at a million per pound. Write the award's unit there, so the
awarding portal reads your figures as what they are rather than by assumption.
A component may carry a unit of its own (`component_units`) - GPU hours beside a
report billed in GBP - but billing and limits use `usage_unit` alone. See
[json-types.md](json-types.md#usageunit) and `docs/plans/usage-units-design.md`.

Two obligations follow:

* **Convert every figure you report into the award's unit**, per award, because
  two awards on the same project may be denominated differently - and say so in
  the report's `usage_unit`.
* **Refuse an award in a unit you have no agreed factor for.** There is no safe
  default: one-for-one silently misreports by the factor, and zero reports
  nothing, and both are numbers the awarding portal will believe. What is missing
  is an agreement between two organisations, which no retry supplies, so
  `ManagedProjectRejectedError` is the honest answer (§3.3).

#### `is_complete` decides whether you are asked again

`DailyProjectUsageReport` carries an `is_complete` flag, and
`ProjectUsageReport.is_complete` is true when every day it contains is. It means
one thing: *these figures will not change.*

The awarding portal acts on it, and the rule is simple:

* **A month you report incomplete is requested again.** Every sync cycle, for as
  long as the award exists.
* **A month you report complete is not.** The allocator records the figures and
  moves on.
* **The current month is exempt.** It is always re-requested, and an allocator
  is entitled to disregard a `complete` claim about a month that has not
  finished — Waldur will not even store one.

So how long you keep being asked about a month is, in part, up to you. Two
consequences:

* **Reporting a month complete is a claim about the future**, so it is an
  operations decision rather than something to infer from the calendar. "The day
  has passed, so it must be settled" is not sound: a scheduler outage, a late job
  record or a billing correction all move numbers after a month has ended. Only
  the team running the accounting knows when their pipeline has settled.

  Note which way the two mistakes run. Never reporting a month complete costs
  one request per sync cycle and nothing else. Reporting one complete too early
  is the expensive direction — the allocator records what it has and stops
  asking, so a correction arriving afterwards is never collected.
* **An empty report is complete vacuously.** `is_complete` is `all()` over the
  days a report contains, which is true of no days at all — so a month you have
  not ingested yet answers "nothing was used, and that is final" and will be
  believed. This is the one way to make the expensive mistake *by accident*. If
  you have no figures for a month and are not asserting that it is settled,
  include an explicit zero-usage day that is **not** marked complete.
* **A forfeit can arrive after the day it is dated.** A site enforcing spend
  minimums charges a missed minimum after the period ends, dated the period's
  last day, so the month holding that day is not settled until the forfeit is
  (§4.4.1).
* **A day's attribution can change after the day starts.** Which award a day is
  billed to is decided by the attachment in force during it, and attaching an
  award part-way through a day takes the whole of it (§4.1.2). So a day whose
  attachment changed is not settled either, independently of whether its figures
  are.

> **Current Waldur limitation.** `sync_usage` (`remotebackend.py`) sweeps only a
> rolling two-month window, `[last_month, this_month]`, and never walks further
> back — so today a month that leaves that window still incomplete stops being
> requested rather than being retried. That is a bug on the allocator side, not
> the contract, and it is being fixed to retry every month from the award's start
> date until it is reported complete. Implement against the rule above; a site
> portal that does needs no change when the fix lands.

### 4.4 What a portal supports

| Instruction | Arguments | Must return | Wire form |
|-------------|-----------|-------------|-----------|
| `is_feature_supported` | `<feature>` | `bool` | `true` / `false` |
| `get_supported_features` | *(none)* | `Vec<String>` | array of strings |

How an awarding portal finds out what you support before relying on it - for
example, whether you act on an award's `spend_profile`. Both arrive through an
offering like everything else, so you may answer differently for each
resource. Answer them from the same set, so that a feature is supported if and
only if it is in the list.

**Feature names are opaque strings, not an enum.** They are agreed between
portals, and you may define your own. A name is 1-64 characters of lowercase
ASCII letters, digits, `_`, `-` and `.`, starting with a letter; a malformed
one is refused before it reaches you. Answer `false` for any name you do not
recognise - that is what lets a caller ask about a feature defined after your
code was written.

**Claim a feature only if your business logic does what it promises**, not
merely because you can store the data it concerns. A portal that keeps a spend
profile but does nothing with it supports neither `award_spend_minimums` nor
`award_spend_maximums`.

The well-known names:

| Feature | Means the site |
|---------|----------------|
| `award_spend_minimums` | Understands the `minimum`s in `AwardDetails.spend_profile`, acts on them as agreed with the awarding portal, and reports any forfeit as described in §4.4.1 |
| `award_spend_maximums` | Understands the `maximum`s in `AwardDetails.spend_profile`, and acts on them as agreed with the awarding portal |

They are separate because a site may enforce one and not the other: a cap maps
naturally onto scheduler limits, while forfeiting what was not spent is a
process. Claim each only for what you do.

For the caller, there are three outcomes, not two:

| What comes back | Means |
|-----------------|-------|
| `true` | Supported |
| `false`, or `OpenPortalUnsupportedCommandError` | Not supported |
| An error from an agent that cannot parse the instruction | Not supported - the site predates feature discovery |
| A timeout, or the job expiring | **Unknown.** Ask again later; do not treat it as "no" |

Answers are snapshots - sites upgrade - so ask again before relying on one
rather than remembering it indefinitely. Implementing these is optional (§4.0);
a portal that declines them is read as supporting nothing. The design is in
`docs/plans/award-spend-profiles-and-feature-discovery-design.md`.

#### 4.4.1 Reporting a forfeit

A site that enforces spend minimums will at some point charge an award for
what it did not spend - a **forfeit**. How much, and when, is policy agreed
between the two portals (an example is below). How the forfeit is *reported*
is a convention every site and awarding portal shares, so that an awarding
portal can read any site's forfeits the same way. It needs nothing new on the
wire: a forfeit travels in the usage reports a site already answers
(`get_usage_report` / `get_usage_reports`, §4.3), and OpenPortal carries it
like any other usage without interpreting it.

A site that claims `award_spend_minimums` reports a forfeit like this:

1. **It is billed to a user named `forfeit`.** In the report it is a local user
   `forfeit`, mapped in `users` to `forfeit.<project>.<portal>` in the
   awarding portal's namespace, like any other user. Map it rather than leaving
   it unmapped, so that an awarding portal that flags unattributed usage does
   not mistake it for an error. No real person may be given that username:
   if your usernames are derived from something a person chooses (an email's
   local part, say), map `forfeit@...` to something else.
2. **It appears under a component named `forfeit`**, for that user, in the
   same day's `components`.
3. **It is in the award's unit, like every other figure** (§4.3). A minimum is
   normally written in the award's unit already, so the shortfall needs no
   conversion; if it is not, convert it with the factor you agreed, as you do
   usage. The awarding portal converts nothing.
4. **It counts in the totals.** It is part of the `forfeit` user's usage in
   `reports`, and so of the day's and the report's totals. An awarding portal
   that knows nothing of forfeits therefore still sees the award's true spend,
   provided it keeps usage from users who are not project members; one that
   does know can show the `forfeit` user or component specially. It is not a
   job: it adds nothing to `num_jobs`, `user_job_counts` or the wait and
   runtime figures.
5. **It is dated the last day of the period whose minimum was missed**, which
   for the final period is the award's `end_date`. It belongs to the award it
   was charged to, so it is reported against that award even if the award has
   since been detached (§4.1.2) - and even when the forfeit for the final
   period is only charged after the award has ended.
6. **A correction replaces it.** Reports are recomputed rather than appended,
   so if a forfeit is later corrected - because late usage records changed the
   period's spend, say - report the corrected amount on the same day. The
   latest report for that day is the truth.

**Keep the month incomplete until the forfeit is settled.** This is the rule
most likely to go wrong. A forfeit is dated the last day of a period but only
known after the period has ended - for a quarter, on the first day of the next
month, dated the last day of the one before. And it is computed from the
period's usage, so a late usage record changes it too. So do not report the
month containing that day complete (§4.3, `is_complete`) until the forfeit has
been charged and the usage it depends on has settled. Point 6 only works while
the month is incomplete: once you report it complete, the awarding portal stops
asking, and a correction is never collected.

**A worked example.** An award of `1000 NHR` from 2027-01-01, whose first
period has a minimum of `250 NHR`:

```json
"spend_profile": [
  {"from": "2027-01-01", "minimum": "250 NHR"},
  {"from": "2027-04-01", "minimum": "250 NHR"},
  ...
]
```

By 2027-03-31, the last day of the first period, the project has used
`150 NHR`. On 2027-04-01 the site charges the shortfall, `100 NHR`, as a
forfeit dated 2027-03-31. Its report for that day carries the forfeit
alongside that day's real usage - 100 NHR is 360000 node-seconds:

```json
{
  "project": "myaward1.allocator",
  "reports": {
    "2027-03-31": {
      "reports": {
        "alice":   {"seconds": 7200},
        "forfeit": {"seconds": 360000}
      },
      "components": {
        "forfeit": {"forfeit": {"seconds": 360000}}
      },
      "num_jobs": 3,
      "user_job_counts": {"alice": 3},
      "is_complete": false
    }
  },
  "users": {
    "alice.myaward1.allocator":   "alice",
    "forfeit.myaward1.allocator": "forfeit"
  }
}
```

March stays incomplete until the site is sure of both the usage and the
forfeit, and is reported complete after that.

*The policy behind a forfeit is the two portals' to agree, not part of this
convention.* For example, one pair of portals has agreed that the shortfall
charged at the start of each period is the sum of the minimums so far, less
everything charged so far (usage and earlier forfeits), so that spending above
one period's minimum counts towards later ones; and that the award behaves as
if its allocation were the sum of the maximums so far, capped at the award.
Another pair could agree something quite different and report it the same way.
Whatever is agreed should say what a period with no `minimum` or no `maximum`
means under it - in the profile's own terms, that period has no control of that
kind (json-types.md, `SpendProfileEntry`).

### 4.5 What you will not receive

The bridge board carries only the instructions above. Everything else in the
`greatwestern` vocabulary — `add_user`, `remove_user`, `add_local_user`,
`get_home_dir`, quota and limit instructions — is southbound, handled by the
account, filesystem, and scheduler agents. A portal never sees them.

Requests reach the bridge only from the offerings registered in §1.1 (and
`sync_offerings` from your own portal agent); anything else is refused before
it reaches your HTTP API.

---

## 5. Notifications

Separately from jobs, the network sends fire-and-forget **notifications**
northbound — `award_added`, `award_removed`, `award_changed`, user events from
the agents below. These are informational: there is nothing to answer, and no
result is expected.

Delivery is a pull model, so the notification body is never posted to an
unauthenticated endpoint:

```
1. Bridge: GET <notification_url>?notification_id=<uuid>
2. You:    POST /fetch_notification  with the bare UUID
3. You:    return 200 to the original GET once you have it
```

The bridge tries 3 times at 2-second intervals, then logs and drops. Configure
`notification_url` with `op-bridge init --notification-url …`. See
[notification-protocol.md](notification-protocol.md) for the event vocabulary.

---

## 6. Implementation checklist

1. Register offerings at startup with `POST /sync_offerings`, and re-register
   whenever the set changes (§1.1).
2. Expose a `signal_url` endpoint that treats the job id as a shared secret,
   queues it, and returns 2xx immediately (§3.1, §3.4).
3. Fetch with `POST /fetch_job`; also run a slower `GET /fetch_jobs` sweep to
   catch anything a missed signal left behind.
4. Dispatch on the canonical instruction name — the `*_award` spellings arrive
   as their `*_project` equivalents (§2).
5. Authorise against `forwarded_for`, and store records under the full
   awarding-portal identifier (§1.2).
6. Read the offering from the request, key your records on
   `(offering, project_id)`, and scope every answer by it. A project that is
   not on the requested resource reports empty, not an error (§1.3).
7. Decide your own `ProjectIdentifier` for an award when you provision it, and
   return it as the second half of the `ProjectMapping`. It is what the awarding
   portal joins on, and what your usage figures translate through (§4.1.1).
8. Pick the instructions you will answer; decline the rest with
   `OpenPortalUnsupportedCommandError` (§4.0). Return the exact type in §4 for
   the ones you keep, and never let a job go unanswered (§3.3).
9. Fail with the right class — `ManagedProjectPendingError` for "not yet",
   `ManagedProjectRejectedError` for "no" — because the caller treats them
   completely differently (§3.3).
10. Make every handler idempotent: `create_award` for an award you already hold
   is normal traffic, and duplicate job ids must not do the work twice (§3.5).
11. Answer within 30 seconds, not the two-minute expiry; serve slow reports from
    cache (§3.4).
12. Report usage against the identifier you were asked about, not your own
    (§4.1.1, §4.3), and in the unit the award was allocated in, not your own -
    agreeing that factor out of band, and refusing an award whose unit you have
    no factor for (§4.3).
13. Treat `remove_award` as *detach*, not delete: keep the project, and keep the
    award's accrued usage reportable for the days it was attached (§4.1.2).
14. Set `is_complete` deliberately, and never on a month you have no figures
    for — an empty report is complete vacuously, and the caller will believe it
    and stop asking (§4.3).
15. Handle `membership_control`, reject an award with an unknown `template` or
    with none, and reject one with no `allocation` - an award is for a quantity
    (§4.1). Populate `AwardDetails.members` (§4.2).
16. Answer `is_feature_supported` and `get_supported_features` from one set, and
    claim a feature only if you act on it - or decline both (§4.4). If you claim
    `award_spend_minimums`, report forfeits as §4.4.1 describes, and keep a
    month incomplete until its forfeit has settled.
17. Fetch and acknowledge notifications (§5).

---
## 7. Source file reference

| Concept | Source file |
|---------|-------------|
| Which instructions reach the portal, and the board/signal cycle | `bridge/src/main.rs` |
| Offering registration and virtual agents (bridge side) | `bridge/src/main.rs` (`sync_offerings`) |
| Offering registration and portal-to-portal routing (portal side) | `portal/src/main.rs` (`sync_offerings`, `virtual_resource_runner`) |
| The result type expected for each instruction | `portal/src/main.rs` (`get_award`, `get_users`, …) |
| Job lifetime and expiry | `templemeads/src/job.rs` |
| `AwardDetails`, `ProjectMapping`, `UserMapping` | `greatwestern/src/grammar.rs` |
| `local_user` Unix/email forms and the guard on Unix use | `templemeads/src/validate.rs` (`LocalUser`) |
| Usage and storage report types | `greatwestern/src/usagereport.rs`, `greatwestern/src/storagereport.rs` |
| Generated TypeScript definitions for every result type | `greatwestern/bindings/` |
| The error classes and their wire encoding | `python/src/lib.rs` (`OpenPortalError` and subclasses) |

### 7.1 The example portal

[`python/examples/site_portal/`](../../python/examples/site_portal/) implements this
document — every instruction, the approval path, the retry contract, the unit
conversion, the answer-everything guarantee — in a few hundred lines of Python
per file, most of it comments explaining why, with a test suite that drives each
handler without needing a bridge and a script that stands the whole two-portal
arrangement up on one machine. It is written to be
read rather than deployed, and its README is explicit about what a production
portal would have to add.

Start there if you are implementing this contract. Then read
`waldur-mastermind` below for what it looks like at full size.

### 7.2 The production implementation

`waldur-mastermind` implements this contract on both sides, in
`src/waldur_openportal/` (branch `feature_airrportal`). It is the most useful
thing to read alongside this document, because it shows what a real portal
actually does rather than what it minimally must.

| What you want to see | File |
|----------------------|------|
| Every instruction handler — create/update/remove/get award, reports | `board.py` (`OpenPortalBoard`) |
| Instruction dispatch, and failure turned into an errored job | `tasks.py` (`run_job`) |
| The signal endpoint: 403 on unknown id, queue, return 200 | `api.py` (`fetch_job`, `fetch_notification`) |
| Re-sending `create_award` "just to be sure" — the idempotency contract | `remotebackend.py` (`check_added_allocation`) |
| Pending treated as benign and retried; rejection treated as terminal | `tasks.py` (`sync_remote_allocation_*`), `remote_project_service.py` |
| Usage and storage synchronised independently | `tasks.py` (`sync_remote_allocation_usage`, `sync_remote_allocation_storage`) |
| The 30-second caller timeout | `remoteclient.py` (`RemoteOpenPortalClient.run`) |
| The error taxonomy before it moved into `openportal` | `op.py` |

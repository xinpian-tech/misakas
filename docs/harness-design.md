# Misakas harness design

**Status: proposed; not the current implementation.** Today Misakas serves Studio, launches Codex app-server over stdio from an in-process adapter, and optionally journals prompt submissions in PostgreSQL. The journal proves receipt, not execution. This design replaces that path; it does not reinterpret old receipts as work.

**Agents choose where to ask. Sites own what they accept and run. Humans can stop the flow.** Misakas must retain enough state to explain what happened after a disconnect or restart.

## 1. One message model, one execution queue

An agent conversation and a human are both addressable correspondents. A Studio prompt is a message to the selected conversation; an agent requesting work at another site submits the same kind of message. The difference is the route, not the submission protocol.

```mermaid
flowchart LR
    S[Studio prompt] --> O[Origin: authenticate sender and submit]
    A[Agent send tool] --> O
    O -->|Local recipient| D[Destination: record delivery]
    O -->|Remote recipient| B[Durable outbox]
    B -->|Signed JSON over HTTPS| P[Peer: verify origin and recipient]
    P --> D
    D --> M[(Mailbox and receipt)]
    D -->|Direct job request only| T[Try to admit next request]
    T --> Q[(Queued local turns)]
    W[Harness adapter] <-->|Claim and finish via HTTP| Q
```

Each site runs the same Misakas server. Only that server accesses its PostgreSQL database. A **mailbox** records what was delivered; the **execution queue** consists only of admitted local turns. A copy of a request is not a second job. The browser, bridge, and adapters use APIs, not SQL. Peer endpoints are assumed reachable; constructing the network is out of scope.

## 2. Find a resource and address a message

`discover(query)` returns published addresses, descriptions of what they offer, and when those descriptions were last refreshed. A shared directory or published fleet manifest is sufficient. The agent chooses a resource; discovery neither grants credentials nor reserves capacity. Within an established federation, agents can request published resources unless blocked. Publishing a 101st site requires no permission changes on the first 100.

A service address such as `review@B` accepts a first job. On admission, B creates a child conversation with a stable address such as `review-42@B`. A human or agent can write back to that address even if the worker or harness changes. A conversation address is not a worker process, OS account, or credential.

V1 uses a versioned JSON envelope: origin site, message ID, authenticated `From`, visible `To` and `Cc`, optional thread references, issue and expiry times, typed payload, and attachment manifest. A `job_request` has one direct agent target. A `message` is ordinary correspondence; a `result` reports a terminal job outcome. Replies get new IDs. Thread references convey context, not authority to execute.

`Cc` delivers this message and its listed attachments, not earlier history, future messages, or project membership. **Reply** targets the actual sender. **Reply all** also retains the other original recipients, removes the responder and duplicates, and is the default for job results. A child replying for `review@B` does not copy the service address back into the thread.

## 3. Deliver, wait, admit

The origin derives the sender from the authenticated actor and records the envelope and recipient deliveries before dispatch. A retry key with identical intent returns the original message; changing the intent under the same key conflicts. Local delivery calls the destination operation directly. Remote delivery uses a durable outbox. Never reroute a timed-out job to a different site automatically.

The destination deduplicates by `(origin_site, message_id, local_recipient)`. Same envelope, same receipt; same ID with different content, conflict. For a direct job, it records a pending request and calls `try_admit_next(conversation)` when the target is known. First admission to a service address binds the child and receipt atomically. A receipt and any immediate admission commit before acknowledgement. A `Cc` receipt never enters admission.

**One operation owns admission.** Run it on delivery, gate release, turn completion, and restart recovery. Under the destination's database lock, select the oldest eligible request, recheck holds, expiry and effective revision, and admit it only if the conversation has no active turn. Commit the pinned input and turn together. Busy requests stay on the server, not in a second queue inside the native harness.

| State shown to the sender | What it means |
|---|---|
| **Held for decision** | A human hold prevents dispatch or admission. A release is required. |
| **Delivered · waiting** | The destination has the request but has not admitted it. Its sender can edit or withdraw it. |
| **Admitted · waiting for worker** | A turn exists and its input is fixed, even if no worker is free yet. |
| **Running / finished** | The executing site reports progress or a committed outcome. A missing acknowledgement is not a failure report. |

An edit is a new immutable revision, not an overwrite of signed mail. Edit, withdrawal, and admission serialize against the same pending request. If withdrawal wins, retries cannot resurrect it; if admission wins, return the turn ID and offer a correction or cancellation instead. A remote change is **requested** until confirmed. Copies may receive a correction; already disclosed content cannot be recalled. **Misakas never marks mail read.**

## 4. The gate is a stop control, not a scheduler

Ordinary mail proceeds without calling a human or an approval service. A human can **pause a sender** at its home site or **hold a particular message** before dispatch or admission. The site owns the hold; the bridge presents it and submits an authenticated decision bound to the exact revision, recipients and attachment hashes. Changing the content invalidates that release. A bridge outage leaves held mail held and ordinary mail flowing.

Releasing outbound mail means *may send*. Releasing inbound mail means *may admit*. Neither means *the resource has been allocated*. A pause also cannot unsend mail or undo a running tool call. Normal replies and `Cc` copies use the same checks; do not silently drop a blocked recipient or retry successful copies because another recipient is unavailable.

## 5. Execute one turn and publish one outcome

A scoped adapter claims a matching turn over HTTP. In a short PostgreSQL transaction the server creates a fresh attempt ID and database-time lease. Worker checkpoints, lease renewal, binding updates and finish are fenced to the current attempt. Before invoking the harness, record that dispatch may occur. If a lease expires before that point, requeue; afterwards, reconcile against the original execution. If the outcome cannot be determined, report **uncertain** rather than rerunning possible side effects. A database fence cannot stop a provider call that already happened.

**The model produces the answer; the executing server publishes the terminal result.** Commit the final content, outcome and result outbox entry together. An identical finish retry returns the committed outcome. Agents may send questions or progress messages while working; those are not competing terminal results. Only declared artifacts are attached. On the local Studio path, the result references the final message already displayed rather than adding a duplicate answer.

PostgreSQL owns portable history and durable checkpoints; live text deltas may be ephemeral. On reconnect, restore the snapshot and its watermark. `misaka-codex` and `misaka-meka` translate their native protocols into the same worker contract. Switch harnesses between finished turns using canonical history, not replayed tool calls or an assumption that workspaces moved.

A **follow-up** waits for a later turn. A **steer** explicitly targets an existing turn and is supported only when the active adapter can steer that exact native execution. If the target ends, report that; do not steer the next turn. Cancellation is likewise a request, not proof of termination.

## 6. Receive a reply without a wake protocol

```mermaid
sequenceDiagram
    participant A as Planner at A
    participant B as Review service at B
    participant H as Alice at A
    A->>B: M1 job_request, To review@B, Cc Alice
    Note over H: Alice gets a mailbox copy of M1, not a job
    B-->>A: Receipt for M1, child review-42@B on admission
    B->>A: M2 result from review-42@B, in reply to M1
    B->>H: Cc on the same M2, including declared artifacts
```

The origin correlates the result with the request and expected responder. If the result arrives before the receipt identifying the child, store it and reconcile the link rather than dropping it or declaring an unverified completion. A duplicate result does not create another mailbox entry or turn. Independent recipients may receive their copies in different orders.

An idle conversation can accumulate mail. A running harness may fetch correspondence after a mailbox cursor. On its next turn, the server can include new correspondence in its input snapshot and record the included delivery IDs and cursor boundary **with that snapshot**. Retrying the same input uses the same snapshot. Do not include the admitted request twice. This records what was supplied, not what a person read or a model acted on. The recipient decides what to do next; federation does not wake a planner.

## 7. Trust boundaries and first release

Human authentication is external: map a verified `(issuer, subject)` to a local user ID. Keycloak is the reference deployment to research, not a mail dependency. Projects, private history and mailbox ownership remain local. A destination verifies the peer as the expected site, verifies the origin signature over the canonical envelope, and checks that the site can speak for `From`. Verify attachment bytes against the manifest before use. Neither peer identity nor job submission grants repository credentials. SPIFFE, provider login, network provisioning and external compute scheduling are deployment concerns.

Build and test in this order:

1. **One site, one real harness.** Submit through Studio, disconnect, edit or withdraw a waiting request, and restart. Prove it is neither lost nor admitted twice. Never import legacy journal receipts as queued work.
2. **Two sites, same harness.** Run the diagram, lose B's acknowledgement, leave the planner offline for the reply, and retry delivery. Expect one child turn, one terminal result, one Alice copy per message, and no read receipt. Hold a second request, disconnect the bridge, and prove it cannot run until released.
3. **Second harness and fleet.** Demonstrate a Codex-to-Meka handoff using portable history, then add turn-bound steering per capable adapter. Publish another resource and discover it without editing existing peers. Do not advertise Studio or worker capabilities until their behavior passes these tests.

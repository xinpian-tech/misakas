-- Misakas Federation Agent Framework schema (docs/harness-design.md).
-- Intentionally separate from legacy `misakas_prompt_submissions`; legacy journal
-- receipts are never imported as queued work.

CREATE TABLE IF NOT EXISTS fed_site_config (
    site_id text PRIMARY KEY,
    public_key_b64 text NOT NULL,
    endpoint text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- External human authentication mapping: verified (issuer, subject) -> local user ID & address.
CREATE TABLE IF NOT EXISTS fed_users (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    issuer text NOT NULL,
    subject text NOT NULL,
    address text NOT NULL,
    display_name text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, issuer, subject),
    UNIQUE (site_id, address)
);

-- Addressable local correspondents: humans, agent conversations, and published services.
CREATE TABLE IF NOT EXISTS fed_correspondents (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    address text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('human', 'conversation', 'service')),
    description text NOT NULL DEFAULT '',
    capabilities jsonb NOT NULL DEFAULT '{}'::jsonb,
    parent_service_address text,
    next_child_seq bigint NOT NULL DEFAULT 0,
    published boolean NOT NULL DEFAULT false,
    mailbox_cursor bigint NOT NULL DEFAULT 0,
    harness_binding jsonb NOT NULL DEFAULT '{}'::jsonb,
    last_harness text,
    hold_inbound boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, address)
);

-- Shared directory / published fleet manifest cache for discover(query) and peer verification.
CREATE TABLE IF NOT EXISTS fed_directory_resources (
    site_id text NOT NULL,
    address text NOT NULL,
    resource_site text NOT NULL,
    kind text NOT NULL,
    description text NOT NULL,
    capabilities jsonb NOT NULL DEFAULT '{}'::jsonb,
    site_endpoint text NOT NULL,
    site_public_key text NOT NULL,
    blocked boolean NOT NULL DEFAULT false,
    refreshed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (site_id, address)
);

-- Immutable signed versioned JSON envelopes (originated or received).
CREATE TABLE IF NOT EXISTS fed_envelopes (
    site_id text NOT NULL,
    origin_site text NOT NULL,
    message_id text NOT NULL,
    content_hash text NOT NULL,
    envelope_json jsonb NOT NULL,
    signature_b64 text NOT NULL,
    from_address text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('job_request', 'message', 'result')),
    in_reply_to text,
    issued_at timestamptz NOT NULL,
    expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (site_id, origin_site, message_id)
);

-- Content-addressed attachment blobs verified against manifest SHA-256 hashes.
CREATE TABLE IF NOT EXISTS fed_attachments (
    site_id text NOT NULL,
    sha256 text NOT NULL,
    media_type text NOT NULL,
    size_bytes bigint NOT NULL,
    bytes bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (site_id, sha256)
);

-- Origin retry key deduplication: identical intent returns original message; changed intent conflicts.
CREATE TABLE IF NOT EXISTS fed_idempotency_keys (
    site_id text NOT NULL,
    sender_address text NOT NULL,
    idempotency_key text NOT NULL,
    intent_hash text NOT NULL,
    message_id text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (site_id, sender_address, idempotency_key)
);

-- Origin per-recipient delivery tracking and job/result correlation.
CREATE TABLE IF NOT EXISTS fed_origin_deliveries (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    message_id text NOT NULL,
    recipient_address text NOT NULL,
    recipient_site text NOT NULL,
    role text NOT NULL CHECK (role IN ('to', 'cc')),
    status text NOT NULL,
    remote_receipt_id text,
    bound_child_address text,
    admitted_turn_id uuid,
    pending_request_id uuid,
    result_message_id text,
    result_verified boolean NOT NULL DEFAULT false,
    last_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, message_id, recipient_address)
);

-- Durable remote delivery outbox (never reroutes timed-out jobs to another site).
CREATE TABLE IF NOT EXISTS fed_outbox (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('envelope', 'control', 'receipt')),
    target_site text NOT NULL,
    target_recipient text NOT NULL,
    message_id text NOT NULL,
    payload_json jsonb NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'delivered', 'failed_permanent')),
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS fed_outbox_pending_idx
    ON fed_outbox (site_id, status, next_attempt_at);

-- Destination mailbox and receipt ledger. Misakas NEVER marks mail read.
CREATE TABLE IF NOT EXISTS fed_mailbox_deliveries (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    receipt_id uuid NOT NULL UNIQUE,
    site_id text NOT NULL,
    origin_site text NOT NULL,
    message_id text NOT NULL,
    local_recipient text NOT NULL,
    delivery_role text NOT NULL CHECK (delivery_role IN ('to', 'cc')),
    content_hash text NOT NULL,
    from_address text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('job_request', 'message', 'result')),
    in_reply_to text,
    bound_child_address text,
    received_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, origin_site, message_id, local_recipient)
);

CREATE INDEX IF NOT EXISTS fed_mailbox_recipient_seq_idx
    ON fed_mailbox_deliveries (site_id, local_recipient, seq);

-- Direct job requests waiting for admission (Cc receipts never enter this table).
CREATE TABLE IF NOT EXISTS fed_pending_requests (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    delivery_seq bigint NOT NULL REFERENCES fed_mailbox_deliveries(seq),
    origin_site text NOT NULL,
    message_id text NOT NULL,
    target_address text NOT NULL,
    conversation_address text,
    current_revision integer NOT NULL DEFAULT 1,
    effective_payload jsonb NOT NULL,
    effective_attachments jsonb NOT NULL DEFAULT '[]'::jsonb,
    effective_content_hash text NOT NULL,
    effective_attachments_hash text NOT NULL,
    recipients_hash text NOT NULL,
    status text NOT NULL CHECK (status IN ('held', 'waiting', 'admitted', 'withdrawn', 'expired', 'rejected')),
    admitted_turn_id uuid,
    expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, origin_site, message_id, target_address)
);

CREATE INDEX IF NOT EXISTS fed_pending_requests_admit_idx
    ON fed_pending_requests (site_id, target_address, status, created_at);

-- Immutable edit revisions for pending requests (never overwrites original signed mail).
CREATE TABLE IF NOT EXISTS fed_request_revisions (
    id uuid PRIMARY KEY,
    request_id uuid NOT NULL REFERENCES fed_pending_requests(id),
    revision integer NOT NULL,
    payload_json jsonb NOT NULL,
    attachments_json jsonb NOT NULL DEFAULT '[]'::jsonb,
    content_hash text NOT NULL,
    attachments_hash text NOT NULL,
    edited_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (request_id, revision)
);

-- Human stop control: pause a sender at its home site.
CREATE TABLE IF NOT EXISTS fed_sender_pauses (
    site_id text NOT NULL,
    sender_address text NOT NULL,
    paused boolean NOT NULL DEFAULT true,
    reason text NOT NULL DEFAULT '',
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (site_id, sender_address)
);

-- Human stop control: hold a specific outbound or inbound message, bound to exact revision & hashes.
CREATE TABLE IF NOT EXISTS fed_holds (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    direction text NOT NULL CHECK (direction IN ('outbound', 'inbound')),
    message_id text NOT NULL,
    origin_delivery_id uuid,
    pending_request_id uuid,
    target_address text NOT NULL,
    revision integer NOT NULL,
    content_hash text NOT NULL,
    recipients_hash text NOT NULL,
    attachments_hash text NOT NULL,
    reason text NOT NULL DEFAULT '',
    status text NOT NULL CHECK (status IN ('pending', 'released', 'rejected', 'invalidated')),
    decided_by text,
    decided_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS fed_holds_status_idx
    ON fed_holds (site_id, status, created_at);

-- Execution queue: consists ONLY of admitted local turns.
CREATE TABLE IF NOT EXISTS fed_turns (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    conversation_address text NOT NULL,
    request_id uuid REFERENCES fed_pending_requests(id),
    origin_site text NOT NULL,
    origin_message_id text NOT NULL,
    input_snapshot jsonb NOT NULL,
    included_delivery_seqs bigint[] NOT NULL DEFAULT '{}',
    mailbox_cursor_after bigint NOT NULL DEFAULT 0,
    turn_kind text NOT NULL DEFAULT 'normal' CHECK (turn_kind IN ('normal', 'compact')),
    status text NOT NULL CHECK (status IN ('queued', 'claimed', 'running', 'reconciling', 'completed', 'failed', 'cancelled', 'uncertain')),
    current_attempt_id uuid,
    outcome_summary text,
    final_message_id uuid,
    result_message_id text,
    cancel_requested_at timestamptz,
    cancel_reason text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);

ALTER TABLE fed_turns
    ADD COLUMN IF NOT EXISTS turn_kind text NOT NULL DEFAULT 'normal'
    CHECK (turn_kind IN ('normal', 'compact'));

-- Enforce at most ONE active turn per conversation at the database level.
CREATE UNIQUE INDEX IF NOT EXISTS fed_turns_one_active_per_conv
    ON fed_turns (site_id, conversation_address)
    WHERE status IN ('queued', 'claimed', 'running', 'reconciling');

-- Fenced worker execution attempts with database-time leases and pre-dispatch marker.
CREATE TABLE IF NOT EXISTS fed_turn_attempts (
    id uuid PRIMARY KEY,
    turn_id uuid NOT NULL REFERENCES fed_turns(id),
    site_id text NOT NULL,
    worker_id text NOT NULL,
    harness text NOT NULL,
    supports_steer boolean NOT NULL DEFAULT false,
    lease_expires_at timestamptz NOT NULL,
    dispatched_at timestamptz,
    finished_at timestamptz,
    status text NOT NULL CHECK (status IN ('claimed', 'dispatched', 'completed', 'failed', 'cancelled', 'uncertain', 'expired_requeued', 'expired_reconciling')),
    binding_snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Durable portable checkpoints and turn event stream with monotonic watermark sequence.
CREATE TABLE IF NOT EXISTS fed_turn_events (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    site_id text NOT NULL,
    conversation_address text NOT NULL,
    turn_id uuid NOT NULL REFERENCES fed_turns(id),
    attempt_id uuid NOT NULL,
    kind text NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS fed_turn_events_conv_seq_idx
    ON fed_turn_events (site_id, conversation_address, seq);

-- Turn-bound steering directives targeting an exact active (turn_id, attempt_id).
CREATE TABLE IF NOT EXISTS fed_turn_steers (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    turn_id uuid NOT NULL REFERENCES fed_turns(id),
    attempt_id uuid NOT NULL,
    instruction text NOT NULL,
    requested_by text NOT NULL,
    delivered_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Portable conversation history owned by PostgreSQL for cross-harness handoffs and Studio reload.
CREATE TABLE IF NOT EXISTS fed_canonical_history (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id uuid NOT NULL UNIQUE,
    site_id text NOT NULL,
    conversation_address text NOT NULL,
    turn_id uuid,
    role text NOT NULL CHECK (role IN ('user', 'assistant', 'system', 'correspondence')),
    harness text,
    content text NOT NULL,
    artifacts jsonb NOT NULL DEFAULT '[]'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS fed_canonical_history_conv_seq_idx
    ON fed_canonical_history (site_id, conversation_address, seq);

-- Append-only compaction checkpoints: preserve full `fed_canonical_history` while bounding
-- portable cross-harness/account handoffs to `[latest summary] + [rows with seq > through_seq]`.
CREATE TABLE IF NOT EXISTS fed_compactions (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id uuid NOT NULL UNIQUE,
    site_id text NOT NULL,
    conversation_address text NOT NULL,
    through_seq bigint NOT NULL,
    summary text NOT NULL,
    trigger text NOT NULL DEFAULT 'manual',
    created_by_harness text,
    created_by_worker_id text,
    turn_id uuid,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS fed_compactions_conv_seq_idx
    ON fed_compactions (site_id, conversation_address, seq DESC);

-- Out-of-order result correlation store: when a Result arrives before the receipt identifying the child.
CREATE TABLE IF NOT EXISTS fed_pending_correlations (
    id uuid PRIMARY KEY,
    site_id text NOT NULL,
    request_message_id text NOT NULL,
    result_origin_site text NOT NULL,
    result_message_id text NOT NULL,
    result_from text NOT NULL,
    outcome text NOT NULL,
    result_payload jsonb NOT NULL,
    reconciled boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (site_id, result_origin_site, result_message_id)
);

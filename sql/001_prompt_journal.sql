CREATE TABLE IF NOT EXISTS misakas_prompt_submissions (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    instance_id text NOT NULL,
    source_session bigint NOT NULL,
    request_id text,
    prompt text NOT NULL,
    model text,
    edit_turn text,
    received_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (instance_id, source_session, request_id)
);

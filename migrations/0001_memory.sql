create table projects (
    id uuid primary key,
    name text not null unique,
    created_at timestamptz not null default now()
);

-- project_id null means personal scope.
create table memories (
    id uuid primary key,
    project_id uuid references projects (id),
    kind text not null check (kind in ('decision', 'convention', 'pitfall', 'handoff')),
    content text not null,
    source text not null,
    agent_generated boolean not null default false,
    superseded_by uuid references memories (id),
    idempotency_key text unique,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    deleted_at timestamptz,
    search tsvector generated always as (to_tsvector('english', content)) stored
);

create index memories_search_idx on memories using gin (search);
create index memories_live_scope_idx on memories (project_id)
    where deleted_at is null and superseded_by is null;

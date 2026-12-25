-- Client tokens. Only the SHA-256 hash is stored; tokens hold 256 random bits,
-- so a slow password hash adds nothing.
create table tokens (
    id uuid primary key,
    name text not null unique,
    hash bytea not null unique,
    operations text[] not null,
    all_projects boolean not null,
    personal boolean not null,
    created_at timestamptz not null default now(),
    revoked_at timestamptz
);

create table token_projects (
    token_id uuid not null references tokens (id) on delete cascade,
    project_id uuid not null references projects (id),
    primary key (token_id, project_id)
);

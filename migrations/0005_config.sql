-- Skill versions are immutable. The digest covers paths, modes and contents.
create table skill_versions (
    digest text primary key,
    skill_id text not null,
    description text not null,
    source text not null,
    revision text,
    created_at timestamptz not null default now()
);

create index skill_versions_skill_idx on skill_versions (skill_id, created_at desc);

create table skill_files (
    digest text not null references skill_versions (digest),
    path text not null,
    executable boolean not null,
    content bytea not null,
    primary key (digest, path)
);

-- project_id null is the personal profile. The unique constraint makes a
-- stale publish fail even when two clients race.
create table config_revisions (
    id uuid primary key,
    project_id uuid references projects (id),
    version integer not null check (version > 0),
    profile jsonb not null,
    published_by text not null,
    created_at timestamptz not null default now(),
    unique nulls not distinct (project_id, version)
);

-- An idempotency key belongs to one scope. A global key let a retry in one
-- project return a record from another.
alter table memories drop constraint memories_idempotency_key_key;
create unique index memories_idempotency_idx
    on memories (project_id, idempotency_key) nulls not distinct
    where idempotency_key is not null;

-- Long records have one vector per chunk. Vectors are derived data: drop the
-- old ones, which cover only the start of a long record, and index again.
delete from memory_embeddings;
alter table memory_embeddings
    drop constraint memory_embeddings_pkey,
    add column chunk integer not null,
    add primary key (memory_id, chunk);

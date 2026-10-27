create extension if not exists vector;

-- One embedding per memory. A row from another model counts as unindexed.
create table memory_embeddings (
    memory_id uuid primary key references memories (id) on delete cascade,
    model text not null,
    embedding vector(384) not null
);

create index memory_embeddings_hnsw_idx on memory_embeddings
    using hnsw (embedding vector_cosine_ops);

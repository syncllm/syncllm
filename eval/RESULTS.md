# Recall evaluation

Measured on 2026-12-25. Hardware: Apple M1, 16 GB RAM, PostgreSQL 17.6, pgvector 0.8.1, release build. Other programs ran at the same time.

## Ranking quality

`syncllm admin eval` with one client. Latency includes the query embedding on the CPU, without HTTP.

37 records, 36 cases, embedding model multilingual-e5-small, top 10 per query.

### Overall

| mode | hit@1 | MRR | recall@5 | violations | p50 ms | p95 ms |
|---|---|---|---|---|---|---|
| lexical | 0.36 | 0.38 | 0.39 | 0 | 0.2 | 0.5 |
| semantic | 0.86 | 0.91 | 1.00 | 0 | 34.2 | 40.6 |
| hybrid | 0.78 | 0.85 | 0.97 | 0 | 34.5 | 50.0 |

### MRR by tag

| tag | cases | lexical | semantic | hybrid |
|---|---|---|---|---|
| exact | 12 | 0.96 | 1.00 | 0.96 |
| paraphrase | 9 | 0.00 | 0.64 | 0.52 |
| ja-to-en | 7 | 0.00 | 1.00 | 1.00 |
| en-to-ja | 3 | 0.00 | 1.00 | 0.83 |
| ja-to-ja | 2 | 0.00 | 1.00 | 1.00 |
| scope | 3 | 0.67 | 1.00 | 1.00 |

### Rank of the expected record per case

`-` means not in the top 10.

| case | tag | query | lexical | semantic | hybrid |
|---|---|---|---|---|---|
| q01 | exact | stripe webhook order status | 1 | 1 | 1 |
| q02 | exact | D1 bound parameters limit | 1 | 1 | 1 |
| q03 | exact | sqlx prepare CI | 1 | 1 | 1 |
| q04 | exact | advisory locks connection pool | 1 | 1 | 1 |
| q05 | exact | nightly reconciliation job | 1 | 1 | 1 |
| q06 | exact | order confirmation emails | 1 | 1 | 1 |
| q07 | exact | Bun or npm | 1 | 1 | 1 |
| q08 | exact | feature flags KV | 1 | 1 | 1 |
| q09 | exact | icon library | 1 | 1 | 1 |
| q10 | exact | what is left on the checkout work? | 2 | 1 | 2 |
| q11 | exact | what remains for the tax report? | 1 | 1 | 1 |
| q12 | exact | OCR scanned PDF | 1 | 1 | 1 |
| q13 | paraphrase | Where does the web shop get hosted? | - | 4 | 4 |
| q14 | paraphrase | how should I represent currency amounts? | - | 1 | 1 |
| q15 | paraphrase | users get logged out after paying | - | 2 | 2 |
| q16 | paraphrase | which tool powers the catalog lookup? | - | 5 | 5 |
| q17 | paraphrase | which programming language and hosting does the accounting backend use? | - | 1 | 4 |
| q18 | paraphrase | how do we roll back a schema update? | - | 1 | 1 |
| q19 | paraphrase | how do clients log in? | - | 3 | 3 |
| q20 | paraphrase | how do we guarantee the books are consistent? | - | 1 | 1 |
| q21 | paraphrase | which package manager should I use? | - | 2 | 7 |
| q22 | ja-to-en | Stripeのwebhookの順番が前後する問題 | - | 1 | 1 |
| q23 | ja-to-en | 消費税レポートの残作業は？ | - | 1 | 1 |
| q24 | ja-to-en | 本番デプロイでマイグレーションが失敗する | - | 1 | 1 |
| q25 | ja-to-en | 商品画像の保存場所 | - | 1 | 1 |
| q26 | ja-to-en | コミットメッセージのルール | - | 1 | 1 |
| q27 | ja-to-en | 金額の小数点の扱い | - | 1 | 1 |
| q28 | ja-to-en | 薬について回答するときの注意 | - | 1 | 1 |
| q29 | en-to-ja | do we log patient phone numbers? | - | 1 | 1 |
| q30 | en-to-ja | holiday opening hours mistakes | - | 1 | 1 |
| q31 | en-to-ja | which full-text search extension for Japanese? | - | 1 | 2 |
| q32 | ja-to-ja | チャットボットの回答に出典を付けるか | - | 1 | 1 |
| q33 | ja-to-ja | 予約変更の評価セットの進捗 | - | 1 | 1 |
| q34 | scope | Fly.io deploy region | 1 | 1 | 1 |
| q35 | scope | where do we store money values and with what precision | - | 1 | 1 |
| q36 | scope | where should I host a Postgres-backed service? | 1 | 1 | 1 |

### Reading these numbers

- The person who wrote the retrieval code also wrote the corpus and the cases. The paraphrase and cross-language cases avoid shared words on purpose, so they favour semantic retrieval.
- With 36 cases, one case changes MRR by about 0.03. Treat differences below 0.05 as noise.
- Lexical recall cannot match Japanese text: the `english` text search configuration does not segment Japanese. pg_bigm or PGroonga would close that gap.

## Held-out cases

`eval/heldout.json` holds 30 queries that were written before any of them was run. They use the same corpus and were written by the same agent that wrote this version.

37 records, 30 cases, embedding model multilingual-e5-small, top 10 per query.

### Overall

| mode | hit@1 | MRR | recall@5 | violations | p50 ms | p95 ms |
|---|---|---|---|---|---|---|
| lexical | 0.57 | 0.58 | 0.60 | 0 | 0.2 | 0.6 |
| semantic | 0.83 | 0.89 | 0.97 | 0 | 39.1 | 64.7 |
| hybrid | 0.87 | 0.90 | 0.97 | 0 | 38.4 | 45.1 |

### MRR by tag

| tag | cases | lexical | semantic | hybrid |
|---|---|---|---|---|
| exact | 8 | 0.88 | 1.00 | 1.00 |
| question | 8 | 0.94 | 0.94 | 1.00 |
| paraphrase | 7 | 0.43 | 0.70 | 0.70 |
| ja | 7 | 0.00 | 0.89 | 0.89 |

### Rank of the expected record per case

`-` means not in the top 10.

| case | tag | query | lexical | semantic | hybrid |
|---|---|---|---|---|---|
| h01 | exact | SameSite=Lax | 1 | 1 | 1 |
| h02 | exact | FTS5 Algolia | 1 | 1 | 1 |
| h03 | exact | PR #142 | 1 | 1 | 1 |
| h04 | exact | KV namespace FLAGS | 1 | 1 | 1 |
| h05 | exact | rust_decimal rounding | 1 | 1 | 1 |
| h06 | exact | Argon2 API keys | 1 | 1 | 1 |
| h07 | exact | nrt region | 1 | 1 | 1 |
| h08 | exact | pg_bigm | - | 1 | 1 |
| h09 | question | what do we use to send emails to a customer after an order? | 1 | 1 | 1 |
| h10 | question | how do we use images in the shop and where do the originals go? | 1 | 1 | 1 |
| h11 | question | which icons can I use in the storefront? | 1 | 2 | 1 |
| h12 | question | what do we use to write logs and what must every line include? | 1 | 1 | 1 |
| h13 | question | why does the deploy fail when migrations run? | 1 | 1 | 1 |
| h14 | question | what is used to run the job that runs every night? | 1 | 1 | 1 |
| h15 | question | how do we use locks with the pool? | 1 | 1 | 1 |
| h16 | question | what do I use for a new web project by default? | 2 | 1 | 1 |
| h17 | paraphrase | toggle a function on for some visitors | - | 4 | 4 |
| h18 | paraphrase | too many placeholders in one statement | - | 1 | 1 |
| h19 | paraphrase | undo a table change that went wrong | 1 | 1 | 1 |
| h20 | paraphrase | compile errors on the build server about SQL | 1 | 1 | 1 |
| h21 | paraphrase | privacy of people who visit the clinic | - | 2 | 2 |
| h22 | paraphrase | style for git history entries | - | 7 | 7 |
| h23 | paraphrase | connect to the database on my laptop | 1 | 1 | 1 |
| h24 | ja | 注文確認メールの送信サービス | - | 1 | 1 |
| h25 | ja | 決済後にログアウトされる | - | 4 | 4 |
| h26 | ja | 毎晩の照合ジョブの実行方法 | - | 1 | 1 |
| h27 | ja | 仕訳の貸借が一致すること | - | 1 | 1 |
| h28 | ja | 祝日の診療時間 | - | 1 | 1 |
| h29 | ja | スキャンしたPDFの文字認識 | - | 1 | 1 |
| h30 | ja | 日本の顧客への返信の文体 | - | 1 | 1 |

### Decision on the default mode

Hybrid scores below semantic on the first set and equal to it on the held-out set. Lexical weights of 0.5, 0.25 and 0.1 gave hybrid an MRR of 0.87 on the first set and 0.89 on the held-out set. All of these differences are within the noise, so the weights stay equal. Hybrid stays the default because it also returns records that have no vector yet.

## Speed with many records

`cargo run --release --example load -- N` over HTTP on the same machine, with the real embedding model for queries. Stored vectors are random, so these tables say nothing about ranking quality at this size.

10000 records in 10 projects, loaded in 10s. Database size 54 mb.

| mode | clients | requests/s | p50 ms | p95 ms | max ms |
|---|---|---|---|---|---|
| lexical | 1 | 272 | 3.2 | 3.6 | 23.1 |
| lexical | 8 | 696 | 10.8 | 15.4 | 24.4 |
| semantic | 1 | 18 | 49.8 | 59.6 | 306.4 |
| semantic | 8 | 31 | 259.9 | 269.3 | 274.2 |
| hybrid | 1 | 20 | 46.6 | 63.3 | 70.8 |
| hybrid | 8 | 31 | 261.0 | 269.0 | 281.0 |

100000 records in 10 projects, loaded in 246s. Database size 442 mb.

| mode | clients | requests/s | p50 ms | p95 ms | max ms |
|---|---|---|---|---|---|
| lexical | 1 | 28 | 36.3 | 39.0 | 72.0 |
| lexical | 8 | 71 | 111.6 | 125.0 | 139.0 |
| semantic | 1 | 7 | 128.3 | 177.4 | 458.4 |
| semantic | 8 | 18 | 442.5 | 571.5 | 660.8 |
| hybrid | 1 | 5 | 194.3 | 293.1 | 324.3 |
| hybrid | 8 | 12 | 661.3 | 807.4 | 939.5 |

The embedding model handles one text at a time. This limits semantic throughput with several clients.

## Memory

The service uses about 1.9 GB after it loads the model, and at most 2.7 GB while it indexes 20 records of 16,000 characters. `--lexical-only` does not load the model.

# Grafeno as a vector store for RAG

**Status: open, written 2026-12-04, updated the same day (Python client
and range filters done).** It records what was done and
measured so that Grafeno can replace a dedicated vector database in a
RAG application, and what is left, in order of importance. Everything here
is opt-in: no earlier feature of the engine changes or goes away.

## Done (on main, not released)

| Commit | What |
| --- | --- |
| 2afb2f2 | Text search finds numbered parts (`artículo 4`, `art. 4`); the first document sets the namespace's language |
| a792a74 | `[embeddings]`: the server embeds texts and queries through an external endpoint (`url`, `model`, `namespaces`, `batch`…), set by file or `grafeno config set` |
| ef6e703 | Recall: a query that names a part (`artículo 4`) is answered by the words, not outvoted by the vectors |
| a5ed7f2 | HNSW levels from a hash of the node id: sequential ids no longer make inserts 6–10 times slower |
| 0144a56 | Search filters by ranges and sets: `where` takes `gt`, `gte`, `lt`, `lte`, `ne` and `in` on property values (GQ and HTTP), checked during the walk; the engine's CI runs the Python SDK's tests |
| SDK 913aed0, 09a7dea | The Python client (`grafeno` 0.1.0, in `grafenodb/grafeno-sdk`, `python/`): `upsert_nodes` in atomic batches, `node_id(key)` for stable ids, `search_vector` with filters, `read_many`; `VectorFilter.where` in both SDKs |

Verified:

- **Same results as a dedicated vector database.** A Python RAG
  application had its store swapped for Grafeno (HTTP: batch `upsert_node`
  with uuid5 ids, `/search` in vector mode, `/read-many` for the texts). On
  the same vectors it returned the same chunks, in the same order, with
  the same scores, at a similar latency.
- **A law of 341 fragments with a real embeddings model:** 93 % of
  questions by article number find the article first, and 100 % of
  questions by topic find it in the first 5 with weighted fusion.
- **Embeddings by the server:** tested with a fake endpoint (tests) and
  with a real local model.

### Scale: 100 000 vectors

768 dimensions around 1 000 cluster centres, normalized, batches of
1 000 over HTTP from one client, 200 queries; both servers in Docker with
8 CPUs and 8 GB, release builds, default settings.

| | Grafeno | Dedicated vector database |
| --- | --- | --- |
| Inserts until searchable | 412/s (243 s) | 742/s (135 s) |
| recall@10, `ef` 32 to 256 | 1.000 | 1.000 |
| p50 / p95, `ef` 64 | 6.0 / 7.5 ms | 5.7 / 6.6 ms |
| p50 / p95, `ef` 256 | 13.1 / 34.9 ms | 9.6 / 12.5 ms |
| Disk | 536 MB | 345 MB |
| Container memory | 2.2 GB | 360 MB |

The engine alone (example `hnsw_recall`) inserts 1 061 vectors/s at 768
dimensions, so about 60 % of the time per insert is outside the HNSW
(HTTP, JSON, the rest of the write). The 1 000 000-vector run was left
out on purpose: 100 000 answered the question for now.

## Pending, by importance

1. **Publish the Python client on PyPI.** Built and tested (on main in
   `grafenodb/grafeno-sdk`, tested by its CI on Python 3.11 to 3.14 and
   by the engine's CI). What is left needs the project's owner: register
   the trusted publisher for `grafeno` on PyPI (this repository, workflow
   `publish.yml`, environment `pypi`), then tag `python-v0.1.0`. Filters
   by range need an engine after 0.7.1.
2. **Memory at scale** (in part done). Measured with the same load: the
   2.2 GB were memory of the process (anonymous), not the page cache
   (about 0.5 GB), and not a leak; a restarted server searching those
   100 000 vectors takes about 420 MB. The cause was the threads that plan
   a batch of inserts: their caches of vectors and links were never kept
   to their share of `vector_cache_mb`, so each kept a large part of the
   graph per batch and the allocator kept it after. Fixed: the process now
   stays near 0.8 GB (517 MB of live heap at the peak, 241 MB of it the
   page cache, `cache_mb`), inserts at 330/s, same recall. What is left:
   the gap to 360 MB is mostly `cache_mb` (lower it on small machines) and
   memory the allocator keeps; disk and the p95 at high `ef` are still to
   study. Original notes:
   **Memory at scale.** 2.2 GB for 100 000 vectors against 360 MB.
   First find out what it is: the page cache of the redb file, which the
   system takes back when needed, or memory the process keeps (decoded
   vectors, caches, allocator). Measure RSS against the file size and
   with a memory limit; then cut what is real. Disk (536 against
   345 MB) and the p95 at high `ef` belong to the same study.
3. ~~**Insert throughput over HTTP.**~~ Done. Profiled: HTTP and JSON
   are not the gap. A batch of 1 000 nodes without vectors costs 0.03 s and
   the client's encoding of 768-dimension vectors about 0.4 s; the rest is
   building the vector graph, which grows from 0.3 s to 1 s per batch as
   the graph reaches 100 000. The 1 061/s of the engine alone came from
   other data (64 clusters, in memory); on that data the engine alone goes
   from 1 436/s at 20 000 to 754/s at 100 000, and the server in memory
   gave 375/s on ours. The CPU went to reading pages (22%), distances
   (24%), link lists and hashing node ids (about 10%). Done: ids hash with
   a fast seeded hasher, 346 to 375/s at 100 000, same recall. A
   `vector_cache_mb` of 1024 gains another tenth at 100 000 for some
   400 MB more, so the default stays. Then the cache keeps the link lists
   of the upper layers when it goes over its budget, and stops storing
   again the node numbers it knows: 391/s. Last, embeddings may go as
   base64 of their floats (`vectors.base64`, used by the Python SDK's
   `upsert_nodes`): 4 MB a batch instead of 17, encoded in 0.03 s instead
   of 0.4, about 30% faster end to end on a small graph. What remains is
   building the graph itself.
4. ~~**Filters in vector search.**~~ Done in 0144a56: ranges and sets of
   property values, in GQ, HTTP and both SDKs.
5. ~~**Release 0.8.0.**~~ Released 2026-12-05.
8. ~~**Large spaces against other vector stores.**~~ Done. On
   100 000 vectors of 768 dimensions with the spread of real text
   embeddings, beside two dedicated vector stores, Grafeno searched fastest
   but had the lowest recall at its default `ef` (0.92 against 0.95 and
   0.99), inserted at about half their speed and took about twice the
   memory. Profiled: inserts spent most of their time reading vectors from
   redb while planning on snapshots. Done: inserts walk the snapshot with
   the quantized vectors; quantized vectors stay in memory between
   transactions for searches and planning (`vector_search_cache_mb`), valid
   while a space's epoch and count of removals stay the same; searches use
   `ef` 128 by default. Engine alone: inserts 795 -> 1 100 per second,
   search 2.1 -> 1.4 ms at `ef` 64, recall 0.92 -> 0.96 at the default.
   Memory: the "twice" came from `docker stats`, which counts the kernel's
   cache of the database file. By resident size, after loading 100 000
   vectors, Grafeno took 547 MiB (peak 973), one store 477 MiB (peak
   2 487) and the other 1 192 MiB. The default `vector_cache_mb` went from
   128 to 32: as fast with the kept quantized vectors, 140 MiB less at the
   peak. One 768-dimension vector of 3 072 bytes per 4 KiB page leaves a
   quarter of the `vectors` table empty; packing them needs another file
   layout, judged not worth it (about 18% of the file at 100 000 vectors,
   for a new layout and its migration). Then inserts, profiled again:
   eight planning threads, then the writer applying every plan alone (29%
   of the time), most of it reading back neighbor lists only to find them
   unchanged. Done: the writer applies plans as they arrive, in order,
   while the threads plan the next ones; lists no other insert of the
   transaction changed are written as planned, encoded by the planning
   thread; AVX2 distances when the processor has them (same bits); walks
   prefetch the vectors of a node's neighbors together. The same writes
   build the same graph (compared list by list). Over HTTP, 100 000
   vectors: 960 -> 1 195 per second against 2 385 for the faster store in
   the same session, search p50 8.0 -> 6.8 ms, peak 830 -> 720 MB. The
   engine alone without disk writes: 1 190 -> 1 590 per second. What is
   left is the walk itself (looking vectors up by node id in a hash map
   and the cache misses that brings) and redb reads of exact vectors and
   lists. Done: the kept quantized vectors are kept by vector number, in
   segments of slots that hold the node's id and its vector, and walks on
   numbered spaces read a list's numbers straight into them (no number to
   id lookups, no hashing of ids, no locks). Same graph and same results
   (compared list by list, with removals and with a cache too small for
   the space). Over HTTP: 1 320 -> 1 430 per second, search p50 5.7 ->
   5.5 ms; engine alone: 1 550 -> 1 730 per second, search p50 at `ef`
   128 1.6 -> 1.2 ms. Keeping each planning thread's lists of numbers did
   not help. What is left: exact distances (comparing each new vector
   with the rest of its transaction, rescoring, choosing neighbors) and
   redb reads of exact vectors and lists; judged not worth the risk of
   further changes to the graph code.
   Recall at scale: on the synthetic vectors (each cluster spread evenly
   over every dimension), recall@10 at the default `ef` fell to 0.82 at
   300 000 and 0.55 at 1 000 000. Not a defect: exact walks for searches
   or for planning, and batches of 50 or 5 000, changed nothing, and no
   vector was unreachable; `m` 32 helped (0.94 -> 0.98 at 100 000) at
   2.4 times the insert time. On real text embeddings (1.1 million
   encyclopedia chunks from a 768-dimension multilingual model, 374 held
   out as queries) recall@10 at `ef` 128 is 0.979 at 100 000, 0.979 at
   300 000 and 0.974 at 1 000 000; 0.99 takes `ef` 200, or 300 at a
   million. The synthetic data was much harder than real embeddings,
   which crowd into far fewer directions. The faster store's 0.99 came
   from searching several segments of each collection (8 graphs), more
   work per search; the other store, one graph per collection, matched
   Grafeno (0.956 against 0.958 at 100 000, `ef` 128). The table and how
   to measure one's own recall (`GET /v1/{ns}/vectors/recall`) are in
   the documentation's sizing page. Left open: `m` of a namespace's own
   embedding graph is fixed at 16 (vector indexes on properties take
   their own).
6. ~~**RAG quality on more corpora.**~~ Done. Six ways of searching,
   measured without the language model on three corpora with relevance
   judgments: scientific claims in English (5 183 documents, 300
   questions), passages in Spanish (10 037 documents, 167 questions) and
   four technical reports (120 chunks, 61 questions by kind). nDCG@10,
   text / vector / hybrid by rank / hybrid weighted 0.5: 0.687 / 0.695 /
   0.718 / 0.732 in English, 0.403 / 0.391 / 0.433 / 0.449 in Spanish;
   on the reports weighted 0.5 tied with text (MRR@10 0.775 and 0.787),
   text winning questions that name codes (hit@1 0.90 against 0.70) and
   weighted winning questions put in other words. Search (`/search`,
   `db.search`) now fuses by scores weighted 0.5 by default; recall keeps
   rank fusion, because with scaled scores the graph lifted the
   neighbors of the best match above a numbered article asked for.
7. ~~**One embeddings model per namespace.**~~ Done. Named providers
   (`[embeddings.providers.<name>]`) beside `[embeddings]`, each with its
   own endpoint and model, embed the namespaces they name; `*` takes the
   rest. Set by command like every setting.

## Notes for whoever continues

- Spaces built before a5ed7f2 keep their raw levels until rebuilt
  (`grafeno compact`, a rebuild of the indexes, or
  `storage apply --reindex-existing`); in a cluster, upgrade every member
  first.
- Measure in Docker only, and delete test containers and volumes when a
  round ends.

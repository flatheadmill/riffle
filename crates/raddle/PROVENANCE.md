# Source provenance

The five-file lifecycle was extracted from `src/raddle/segment/` at Tantivy
commit `1d96b78108833d7f0f60fd4aba734cb752925023`, accepted in Raddle Level 002.
The earlier single-image Level 001 kernel is historical evidence at
`63912c3b82c8c0f5fbe50e9ba6482bed46c23927`; it is not part of this library.
The independent missing-plugin merge guard (`35c6f0eda`) is not a dependency.

This crate uses the public plugin interface at Tantivy
`a6a086c8cc703fecdee09d4c480a5a734c77e96c`. The v0 type name, schema hash
preimage, component names and logical byte format are unchanged. Engine-private
mapping access is replaced with public parent iteration and permutation inversion.
Tests use public segment/directory construction and production UUID generation.

Old-code golden fixtures identify their source commit and input tuples. Only
header bytes 56–71 (segment UUID) are normalized for cross-segment comparison;
each raw header is independently validated against its actual segment first.

The optional schema probe is shared across two plugin revisions. The original
leaf lineage at Tantivy `37bef7c` intentionally predates the validated bundles
retained by segment readers on `a6a086c`. Applying the probe alone does not
change the plugin revision or bring that reader lifecycle to the earlier leaf.

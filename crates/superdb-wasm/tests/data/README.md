Inputs for `api.mjs`, written by Go's `super`:

- `arrays-3000.bsup.gz`: `[[[…1…]]]` nested 3,000 deep, as BSUP
  (`super -f bsup`), gzipped.
- `records-3000.parquet.gz`: `{"a":{"a":…1…}}` nested 3,000 deep, as
  Parquet (`super -f parquet`), gzipped.
- `a12.parquet`: `{a:1}` and `{a:2}` as Parquet.

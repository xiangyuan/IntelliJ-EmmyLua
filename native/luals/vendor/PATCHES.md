# Vendored `emmylua_code_analysis` 0.25.1 Patches

`native/luals/vendor/emmylua_code_analysis` is upstream `emmylua_code_analysis 0.25.1` (MIT) with three targeted performance patches eliminating an O(K^3) workspace indexing blowup on real-world Lua/Unity repos where standalone unit tests mock global helpers (`import`, `Class`, `isNull`, `localize`, etc.) across 100+ files:

1. `src/semantic/infer/infer_name.rs` (`infer_global_type`):
   - Eliminates cloning and sorting `decl_ids` on every global identifier lookup.
   - Prioritizes `std` and `.d.lua` (`meta`) definitions over workspace redefinitions.
   - Caps global function union aggregation to `MAX_GLOBAL_FUNC_UNION = 6` and calls `union_type_all` once instead of folding `TypeOps::Union.apply` inside the loop.
2. `src/db_index/type/type_ops/union_type.rs`:
   - `canonicalize_callable_union`: deduplicates callable types in O(N) with `HashSet` instead of O(N^2) repeated `to_doc_func_type()` allocations.
   - `union_type_all`: folds with `union_type_impl` and runs `canonicalize_callable_union` once at the end instead of on every intermediate step.
3. `src/semantic/infer/infer_call/mod.rs` (`infer_union`):
   - Caps callable union overload evaluation to 12 members.

Benchmark on a real 1,452-file / 28 MB Unity Lua workspace (`tio-cook/Product/Lua`):
- Before: `118.62s` (`lua analyze`: `101.27s`, `resolve analyze`: `12.82s`)
- After: `~6.5s` (18x faster, indexing all 1,452 files without excluding tests)

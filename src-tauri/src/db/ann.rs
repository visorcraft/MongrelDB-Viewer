use mongreldb_core::schema::{AlterColumn, ColumnFlags, IndexKind, TypeId};
use mongreldb_core::{EmbeddingSource, RowId, TextSearchOptions, Value};

use crate::db::session::DbSession;
use crate::db::sql::run_sql;
use crate::embeddings::{EmbeddingHub, DEFAULT_DIM, DEFAULT_PROVIDER_ID};
use crate::error::{AppError, AppResult};
use crate::models::{
    Bm25SearchRequest, InstallAnnRequest, InstallAnnResult, SearchProvenance,
    SemanticSearchRequest, SqlRequest, SqlResult,
};

/// Install an ANN surface on a table.
///
/// - Ensures an Embedding column (default dim 384)
/// - Creates an Ann secondary index via SQL (default **hnsw × dense** f32 cosine)
/// - Optionally backfills vectors from a text column using the selected provider
///
/// MongrelDB 0.63+: algorithm (`hnsw` / `diskann` / `ivf`) is independent of
/// quantization (`dense` / `binary_sign` / `product`). Supported pairs match
/// the engine: `hnsw × {binary_sign, dense, product}`, `diskann × dense`,
/// `ivf × dense`.
pub async fn install_dense_ann(
    db: &DbSession,
    embeddings: &EmbeddingHub,
    req: InstallAnnRequest,
) -> AppResult<InstallAnnResult> {
    let table = req.table.trim().to_string();
    if table.is_empty() {
        return Err(AppError::msg("table name required"));
    }
    let emb_col = req
        .embedding_column
        .as_deref()
        .unwrap_or("embedding")
        .to_string();
    let dim = req.dimension.unwrap_or(DEFAULT_DIM);
    if dim == 0 || dim > 4096 {
        return Err(AppError::msg("dimension must be between 1 and 4096"));
    }
    let quantization = normalize_quantization(req.quantization.as_deref())?;
    let algorithm = normalize_algorithm(req.algorithm.as_deref())?;
    validate_ann_pair(algorithm, quantization)?;
    if quantization == "product" {
        let nsub = req.product_num_subvectors.ok_or_else(|| {
            AppError::msg(
                "product quantization requires productNumSubvectors (must divide dimension)",
            )
        })?;
        if nsub == 0 || !dim.is_multiple_of(u32::from(nsub)) {
            return Err(AppError::msg(format!(
                "productNumSubvectors ({nsub}) must be > 0 and evenly divide dimension ({dim})"
            )));
        }
        let bits = req.product_bits.unwrap_or(8);
        if bits != 8 {
            return Err(AppError::msg(
                "product bitsPerSubvector must be 8 (only value supported by the engine)",
            ));
        }
    }
    let quant_label = quantization_label(quantization);
    let algo_label = algorithm_label(algorithm);
    let rebuild = req.rebuild.unwrap_or(false);
    let mut index_name = req
        .index_name
        .clone()
        .unwrap_or_else(|| format!("{table}_{emb_col}_ann"));
    let provider_id = req
        .provider_id
        .clone()
        .unwrap_or_else(|| DEFAULT_PROVIDER_ID.to_string());
    let text_col = req
        .source_text_column
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if text_col.as_deref() == Some(emb_col.as_str()) {
        return Err(AppError::msg(
            "source text column and embedding column must be different",
        ));
    }
    let prepared = text_col
        .as_deref()
        .map(|text_col| {
            let limit = req.backfill_limit.unwrap_or(usize::MAX);
            if limit == 0 {
                return Err(AppError::msg("backfillLimit must be greater than zero"));
            }
            prepare_backfill(
                db,
                embeddings,
                &table,
                text_col,
                dim,
                Some(provider_id.as_str()),
                limit,
            )
        })
        .transpose()?;
    if prepared.as_ref().is_some_and(|rows| !rows.is_empty()) {
        embeddings.register_on_database(&db.database, Some(provider_id.as_str()))?;
    }

    // Mutate schema synchronously; no awaits while table guards are live.
    // ANN presence is durable in the table schema - survives close/reopen.
    let mut has_ann = ensure_embedding_column_and_check_ann(db, &table, &emb_col, dim)?;
    if has_ann {
        index_name = existing_ann_index_name(db, &table, &emb_col).unwrap_or(index_name);
    }

    // Already fully installed and no re-embed / rebuild requested - do nothing.
    if has_ann && text_col.is_none() && !rebuild {
        let existing = existing_ann_quantization(db, &table, &emb_col).unwrap_or(quantization);
        let existing_algo = existing_ann_algorithm(db, &table, &emb_col).unwrap_or(algorithm);
        return Ok(InstallAnnResult {
            table: table.clone(),
            embedding_column: emb_col,
            dimension: dim,
            index_name,
            rows_embedded: 0,
            already_ready: true,
            quantization: existing.to_string(),
            algorithm: existing_algo.to_string(),
            rebuilt: false,
            message: format!(
                "{} {} ANN already active on {table} ({dim}-d, quant={existing}). Stored with the database - no install needed. Use rebuild to change algorithm/quantization.",
                algorithm_label(existing_algo),
                quantization_label(existing),
            ),
        });
    }
    let create_sql = (!has_ann || rebuild)
        .then(|| build_create_ann_sql(&index_name, &table, &emb_col, algorithm, quantization, &req))
        .transpose()?;

    let rows_embedded = if let Some(prepared) = prepared {
        let updated = backfill_embeddings(db, &table, &emb_col, prepared)?;
        if updated > 0 {
            stamp_embedding_source(db, &table, &emb_col, embeddings, Some(provider_id.as_str()))?;
        }
        updated
    } else {
        0
    };

    let mut rebuilt = false;
    if rebuild && has_ann {
        let drop_sql = format!("DROP INDEX {index_name} ON {table}");
        db.session
            .run(&drop_sql)
            .await
            .map_err(|e| AppError::sql(format!("DROP INDEX failed: {e}")))?;
        has_ann = false;
        rebuilt = true;
    }

    if !has_ann {
        let create_sql = create_sql
            .as_deref()
            .ok_or_else(|| AppError::msg("ANN create plan missing"))?;
        db.session
            .run(create_sql)
            .await
            .map_err(|e| AppError::sql(format!("CREATE INDEX failed: {e}")))?;
    }

    let active_quant = if has_ann && !rebuilt {
        existing_ann_quantization(db, &table, &emb_col).unwrap_or(quantization)
    } else {
        quantization
    };
    let active_algo = if has_ann && !rebuilt {
        existing_ann_algorithm(db, &table, &emb_col).unwrap_or(algorithm)
    } else {
        algorithm
    };

    let message = if rebuilt {
        format!(
            "Rebuilt {algo_label} {quant_label} ANN on {table} ({dim}-d, algorithm={algorithm}, quantization={quantization}). Provider={provider_id}. Rows embedded={rows_embedded}."
        )
    } else if has_ann {
        format!(
            "{} {} ANN already active on {table} ({dim}-d, {active_quant}). Re-embedded {rows_embedded} rows via {provider_id}.",
            algorithm_label(active_algo),
            quantization_label(active_quant)
        )
    } else {
        format!(
            "{algo_label} {quant_label} ANN ready on {table} ({dim}-d, algorithm={algorithm}, quantization={quantization}). Provider={provider_id}. Rows embedded={rows_embedded}."
        )
    };

    Ok(InstallAnnResult {
        table: table.clone(),
        embedding_column: emb_col,
        dimension: dim,
        index_name,
        rows_embedded,
        already_ready: has_ann && !rebuilt,
        quantization: active_quant.to_string(),
        algorithm: active_algo.to_string(),
        rebuilt,
        message,
    })
}

/// Build `CREATE INDEX … USING ann … WITH (…)` for the requested backend pair.
fn build_create_ann_sql(
    index_name: &str,
    table: &str,
    emb_col: &str,
    algorithm: &str,
    quantization: &str,
    req: &InstallAnnRequest,
) -> AppResult<String> {
    let m = req.m.unwrap_or(16);
    let efc = req.ef_construction.unwrap_or(64);
    let efs = req.ef_search.unwrap_or(64);
    let mut with = vec![
        format!("m = {m}"),
        format!("ef_construction = {efc}"),
        format!("ef_search = {efs}"),
        format!("algorithm = '{algorithm}'"),
        format!("quantization = '{quantization}'"),
    ];
    match algorithm {
        "diskann" => {
            if let Some(r) = req.diskann_r {
                with.push(format!("diskann_r = {r}"));
            }
            if let Some(l) = req.diskann_l {
                with.push(format!("diskann_l = {l}"));
            }
            if let Some(b) = req.diskann_beam_width {
                with.push(format!("beam_width = {b}"));
            }
        }
        "ivf" => {
            if let Some(n) = req.ivf_nlist {
                with.push(format!("nlist = {n}"));
            }
            if let Some(n) = req.ivf_nprobe {
                with.push(format!("nprobe = {n}"));
            }
        }
        _ => {}
    }
    if quantization == "product" {
        let nsub = req
            .product_num_subvectors
            .ok_or_else(|| AppError::msg("product quantization requires productNumSubvectors"))?;
        let bits = req.product_bits.unwrap_or(8);
        with.push(format!("num_subvectors = {nsub}"));
        with.push(format!("bits_per_subvector = {bits}"));
    }
    Ok(format!(
        "CREATE INDEX {index_name} ON {table} USING ann ({emb_col}) WITH ({})",
        with.join(", ")
    ))
}

/// Normalize user/API quantization to engine SQL literals.
fn normalize_quantization(raw: Option<&str>) -> AppResult<&'static str> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("dense"),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "dense" => Ok("dense"),
            "binary_sign" | "binary-sign" | "binary" | "hamming" => Ok("binary_sign"),
            "product" | "pq" => Ok("product"),
            other => Err(AppError::msg(format!(
                "quantization must be 'dense', 'binary_sign', or 'product', got {other:?}"
            ))),
        },
    }
}

fn normalize_algorithm(raw: Option<&str>) -> AppResult<&'static str> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("hnsw"),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "hnsw" => Ok("hnsw"),
            "diskann" | "disk-ann" | "vamana" => Ok("diskann"),
            "ivf" => Ok("ivf"),
            other => Err(AppError::msg(format!(
                "algorithm must be 'hnsw', 'diskann', or 'ivf', got {other:?}"
            ))),
        },
    }
}

/// Engine-supported algorithm × quantization pairs (0.63+).
fn validate_ann_pair(algorithm: &str, quantization: &str) -> AppResult<()> {
    let ok = matches!(
        (algorithm, quantization),
        ("hnsw", "binary_sign")
            | ("hnsw", "dense")
            | ("hnsw", "product")
            | ("diskann", "dense")
            | ("ivf", "dense")
    );
    if ok {
        Ok(())
    } else {
        Err(AppError::msg(format!(
            "unsupported ANN pair algorithm={algorithm:?} quantization={quantization:?}; \
             supported: hnsw×{{binary_sign,dense,product}}, diskann×dense, ivf×dense"
        )))
    }
}

fn quantization_label(q: &str) -> &'static str {
    match q {
        "binary_sign" => "BinarySign",
        "product" => "Product",
        _ => "Dense",
    }
}

fn algorithm_label(a: &str) -> &'static str {
    match a {
        "diskann" => "DiskANN",
        "ivf" => "IVF",
        _ => "HNSW",
    }
}

fn existing_ann_quantization(db: &DbSession, table: &str, emb_col: &str) -> Option<&'static str> {
    let handle = db.database.table(table).ok()?;
    let guard = handle.lock();
    let schema = guard.schema();
    let emb_id = schema.columns.iter().find(|c| c.name == emb_col)?.id;
    let idx = schema
        .indexes
        .iter()
        .find(|idx| idx.kind == IndexKind::Ann && idx.column_id == emb_id)?;
    match idx.options.ann.as_ref().map(|o| &o.quantization) {
        Some(mongreldb_core::schema::AnnQuantization::Dense) => Some("dense"),
        Some(mongreldb_core::schema::AnnQuantization::Product { .. }) => Some("product"),
        Some(mongreldb_core::schema::AnnQuantization::BinarySign) | None => Some("binary_sign"),
    }
}

fn existing_ann_algorithm(db: &DbSession, table: &str, emb_col: &str) -> Option<&'static str> {
    use mongreldb_core::schema::AnnAlgorithm;
    let handle = db.database.table(table).ok()?;
    let guard = handle.lock();
    let schema = guard.schema();
    let emb_id = schema.columns.iter().find(|c| c.name == emb_col)?.id;
    let idx = schema
        .indexes
        .iter()
        .find(|idx| idx.kind == IndexKind::Ann && idx.column_id == emb_id)?;
    match idx.options.ann.as_ref().map(|o| o.algorithm) {
        Some(AnnAlgorithm::DiskAnn) => Some("diskann"),
        Some(AnnAlgorithm::Ivf) => Some("ivf"),
        Some(AnnAlgorithm::Hnsw) | None => Some("hnsw"),
    }
}

fn existing_ann_index_name(db: &DbSession, table: &str, emb_col: &str) -> Option<String> {
    let handle = db.database.table(table).ok()?;
    let guard = handle.lock();
    let schema = guard.schema();
    let emb_id = schema.columns.iter().find(|c| c.name == emb_col)?.id;
    schema
        .indexes
        .iter()
        .find(|idx| idx.kind == IndexKind::Ann && idx.column_id == emb_id)
        .map(|idx| idx.name.clone())
}

fn ensure_embedding_column_and_check_ann(
    db: &DbSession,
    table: &str,
    emb_col: &str,
    dim: u32,
) -> AppResult<bool> {
    let handle = db.database.table(table).map_err(AppError::db)?;
    let schema = handle.lock().schema().clone();
    let existing = schema.columns.iter().find(|c| c.name == emb_col);
    match existing {
        Some(col) => match &col.ty {
            TypeId::Embedding { dim: d } if *d == dim => {}
            TypeId::Embedding { dim: d } => {
                return Err(AppError::msg(format!(
                    "column {emb_col} already exists as Embedding({d}); expected Embedding({dim})"
                )));
            }
            other => {
                return Err(AppError::msg(format!(
                    "column {emb_col} already exists with type {other:?}"
                )));
            }
        },
        None => {
            db.database
                .add_column(
                    table,
                    emb_col,
                    TypeId::Embedding { dim },
                    ColumnFlags::empty().with(ColumnFlags::NULLABLE),
                    None,
                )
                .map_err(AppError::db)?;
        }
    }

    let handle = db.database.table(table).map_err(AppError::db)?;
    let schema = handle.lock().schema().clone();
    let emb_id = schema
        .columns
        .iter()
        .find(|c| c.name == emb_col)
        .map(|c| c.id);
    let has_ann = schema
        .indexes
        .iter()
        .any(|idx| idx.kind == IndexKind::Ann && emb_id.is_some_and(|id| idx.column_id == id));
    Ok(has_ann)
}

fn table_column_id(db: &DbSession, table: &str, column: &str) -> AppResult<u16> {
    let handle = db.database.table(table).map_err(AppError::db)?;
    let guard = handle.lock();
    guard
        .schema()
        .columns
        .iter()
        .find(|c| c.name == column)
        .map(|c| c.id)
        .ok_or_else(|| AppError::msg(format!("column `{column}` not found on `{table}`")))
}

fn table_column_names(db: &DbSession, table: &str) -> AppResult<Vec<String>> {
    let handle = db.database.table(table).map_err(AppError::db)?;
    let guard = handle.lock();
    Ok(guard
        .schema()
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect())
}

fn require_column(db: &DbSession, table: &str, col: &str) -> AppResult<()> {
    let names = table_column_names(db, table)?;
    if names.iter().any(|n| n == col) {
        return Ok(());
    }
    Err(AppError::msg(format!(
        "Table `{table}` has no column `{col}`. Available columns: {}. \
         Pick a real text column for backfill (e.g. payload/kind on events, body on documents).",
        if names.is_empty() {
            "(none)".into()
        } else {
            names.join(", ")
        }
    )))
}

fn require_ann_surface(db: &DbSession, table: &str, emb_col: &str) -> AppResult<()> {
    require_column(db, table, emb_col)?;
    let handle = db.database.table(table).map_err(AppError::db)?;
    let guard = handle.lock();
    let schema = guard.schema();
    let emb_id = schema
        .columns
        .iter()
        .find(|c| c.name == emb_col)
        .map(|c| c.id);
    let has_ann = schema
        .indexes
        .iter()
        .any(|idx| idx.kind == IndexKind::Ann && emb_id.is_some_and(|id| idx.column_id == id));
    if has_ann {
        return Ok(());
    }
    Err(AppError::msg(format!(
        "Table `{table}` has no ANN index on `{emb_col}`. \
         Use Install ANN first (Dense f32 cosine by default; pick a text column that exists on this table)."
    )))
}

#[allow(clippy::too_many_arguments)]
fn prepare_backfill(
    db: &DbSession,
    embeddings: &EmbeddingHub,
    table: &str,
    text_col: &str,
    dim: u32,
    provider_id: Option<&str>,
    limit: usize,
) -> AppResult<Vec<(RowId, Vec<f32>)>> {
    require_column(db, table, text_col)?;
    let text_col_id = table_column_id(db, table, text_col)?;
    let principal = db.database.principal();
    let rows = db
        .database
        .rows_for(table, principal.as_ref())
        .map_err(AppError::db)?;
    let pending: Vec<(RowId, String)> = rows
        .into_iter()
        .filter_map(|row| {
            let value = row.columns.get(&text_col_id)?;
            let text = match core_value_json(value) {
                serde_json::Value::Null => return None,
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            (!text.is_empty()).then_some((row.row_id, text))
        })
        .collect();
    if pending.len() > limit {
        return Err(AppError::msg(format!(
            "backfillLimit {limit} is smaller than {} eligible rows; raise or omit the limit",
            pending.len()
        )));
    }

    let mut prepared = Vec::with_capacity(pending.len());
    for chunk in pending.chunks(32) {
        let texts: Vec<String> = chunk.iter().map(|(_, text)| text.clone()).collect();
        let emb = embeddings.embed(&texts, provider_id)?;
        if emb.dimension != dim
            || emb
                .vectors
                .iter()
                .any(|vector| vector.len() != dim as usize)
        {
            return Err(AppError::Embedding(format!(
                "provider returned dim {}, expected {dim}",
                emb.dimension
            )));
        }
        if emb.vectors.len() != chunk.len() {
            return Err(AppError::Embedding(format!(
                "provider returned {} vectors for {} texts",
                emb.vectors.len(),
                chunk.len()
            )));
        }
        if emb.vectors.iter().flatten().any(|value| !value.is_finite()) {
            return Err(AppError::Embedding(
                "provider returned a non-finite embedding value".into(),
            ));
        }
        for ((row_id, _), vector) in chunk.iter().zip(emb.vectors) {
            prepared.push((*row_id, vector));
        }
    }
    Ok(prepared)
}

fn backfill_embeddings(
    db: &DbSession,
    table: &str,
    emb_col: &str,
    prepared: Vec<(RowId, Vec<f32>)>,
) -> AppResult<u64> {
    let emb_col_id = table_column_id(db, table, emb_col)?;
    let updated = prepared.len() as u64;
    let updates = prepared
        .into_iter()
        .map(|(row_id, vector)| (row_id, vec![(emb_col_id, Value::Embedding(vector))]))
        .collect();
    db.database
        .transaction_for_current_principal(move |transaction| {
            transaction.update_many(table, updates)?;
            Ok(())
        })
        .map_err(AppError::db)?;
    Ok(updated)
}

/// Embed the query and build primary + fallback SQL.
///
/// When `exact_rerank` is true (default), primary uses `ann_search_exact` so
/// results are similarity-ranked - not table order from a raw HNSW prefilter.
/// HNSW prefilter width (`candidate_k`) is wider than the final limit so exact
/// cosine rerank can reorder meaningfully.
/// Fallback is always `WHERE ann_search(...)` if exact is unavailable.
pub fn plan_semantic_search(
    embeddings: &EmbeddingHub,
    req: &SemanticSearchRequest,
    exact_proj_cols: &str,
) -> AppResult<(usize, String, String)> {
    let k = req.k.unwrap_or(5).clamp(1, 1000);
    // Pull a wider HNSW candidate set, then exact-rerank down to k.
    let candidate_k = k.saturating_mul(20).clamp(k, 1000);
    let emb = embeddings.embed(std::slice::from_ref(&req.query), req.provider_id.as_deref())?;
    let vector = emb
        .vectors
        .into_iter()
        .next()
        .ok_or_else(|| AppError::Embedding("empty embedding".into()))?;
    let vec_lit = format!(
        "[{}]",
        vector
            .iter()
            .map(|f| format!("{f}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let projection = req.projection.clone().unwrap_or_else(|| "*".into());

    let primary = if req.exact_rerank.unwrap_or(true) {
        format!(
            "SELECT * FROM ann_search_exact('{}', '{}', '{vec_lit}', {candidate_k}, {k}, 'cosine', '{exact_proj_cols}')",
            req.table, req.embedding_column
        )
    } else {
        format!(
            "SELECT {projection} FROM {} WHERE ann_search({}, '{vec_lit}', {k})",
            req.table, req.embedding_column
        )
    };
    let fallback = format!(
        "SELECT {projection} FROM {} WHERE ann_search({}, '{vec_lit}', {k})",
        req.table, req.embedding_column
    );
    Ok((k, primary, fallback))
}

/// Drop rows whose cosine similarity is below `min_score`.
///
/// Accepts `exact_score` (SQL ann_search_exact, higher better) or native
/// `score` when `score_kind` is `ann_cosine_distance` (lower better → convert
/// via `1 - distance`).
fn apply_min_score(mut result: SqlResult, min_score: Option<f32>) -> SqlResult {
    let Some(threshold) = min_score else {
        return result;
    };
    if threshold <= 0.0 {
        return result;
    }
    let exact_idx = result
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("exact_score"));
    let score_idx = result
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("score"));
    let kind_idx = result
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("score_kind"));

    result.rows.retain(|row| {
        if let Some(idx) = exact_idx {
            return row
                .get(idx)
                .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)))
                .map(|s| s as f32 >= threshold)
                .unwrap_or(true);
        }
        if let (Some(s_idx), Some(k_idx)) = (score_idx, kind_idx) {
            let kind = row.get(k_idx).and_then(|v| v.as_str()).unwrap_or("");
            if kind == "ann_cosine_distance" {
                let dist = row.get(s_idx).and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
                return (1.0 - dist) >= threshold;
            }
        }
        true
    });
    result.row_count = result.rows.len();
    result
}

/// Column list for `ann_search_exact` projection arg. Direct sessions inspect
/// the table schema; server falls back to a safe default.
pub fn resolve_exact_projection(db: Option<&DbSession>, req: &SemanticSearchRequest) -> String {
    let projection = req.projection.clone().unwrap_or_else(|| "*".into());
    if projection != "*" {
        return projection;
    }
    match db {
        Some(db) => guess_projection(db, &req.table),
        None => "id".into(),
    }
}

/// Direct-session path (used by install/tests and as the preferred branch of
/// the connection-aware runner).
///
/// Prefers MongrelDB 0.64 **native `retrieve_text`** (engine embeds under the
/// active semantic identity, returns provenance). Falls back to SQL
/// `ann_search_exact` when the native path is not ready (no provider registry
/// binding, older roots, etc.).
pub async fn semantic_search(
    db: &DbSession,
    embeddings: &EmbeddingHub,
    mut req: SemanticSearchRequest,
) -> AppResult<SqlResult> {
    require_ann_surface(db, &req.table, &req.embedding_column)?;
    bind_search_provider(db, &mut req)?;

    match try_native_retrieve_text(db, embeddings, &req) {
        Ok(result) => return Ok(apply_min_score(result, req.min_score)),
        Err(e) => {
            tracing::debug!(
                "native retrieve_text unavailable on {}: {e}; falling back to SQL ann_search_exact",
                req.table
            );
        }
    }

    let proj_cols = resolve_exact_projection(Some(db), &req);
    let (k, sql, fallback) = plan_semantic_search(embeddings, &req, &proj_cols)?;

    let raw = match run_sql(
        db,
        SqlRequest {
            sql,
            max_rows: Some(k),
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e1) => run_sql(
            db,
            SqlRequest {
                sql: fallback,
                max_rows: Some(k),
            },
        )
        .await
        .map_err(|e2| AppError::sql(format!("semantic search failed: {e1}; fallback: {e2}")))?,
    };
    let mut raw = apply_min_score(raw, req.min_score);
    if raw.search_mode.is_none() {
        raw.search_mode = Some("sql_ann_exact".into());
    }
    Ok(raw)
}

/// Engine-native text → embed under semantic identity → ANN (0.64+).
fn try_native_retrieve_text(
    db: &DbSession,
    embeddings: &EmbeddingHub,
    req: &SemanticSearchRequest,
) -> AppResult<SqlResult> {
    let started = std::time::Instant::now();
    let k = req.k.unwrap_or(5).clamp(1, 1000);

    // Ensure the process-local provider is loaded and registered on this root.
    if req.provider_id.as_deref().unwrap_or(DEFAULT_PROVIDER_ID) == DEFAULT_PROVIDER_ID {
        embeddings.ensure_local_default()?;
    }
    embeddings.register_on_database(&db.database, req.provider_id.as_deref())?;

    let emb_col_id = embedding_column_id(db, &req.table, &req.embedding_column)?;
    let retrieved = db
        .database
        .retrieve_text(
            &req.table,
            emb_col_id,
            &req.query,
            TextSearchOptions::new(k),
        )
        .map_err(|e| AppError::msg(format!("retrieve_text: {e}")))?;

    let prov = &retrieved.provenance;
    let fp = prov.semantic_identity.fingerprint_sha256();
    let provenance = SearchProvenance {
        provider_id: prov.semantic_identity.provider_id.clone(),
        provider_version: prov.semantic_identity.provider_version.clone(),
        model_id: prov.semantic_identity.model_id.clone(),
        model_version: prov.semantic_identity.model_version.clone(),
        dimension: prov.semantic_identity.dimension,
        fingerprint_short: fp.iter().take(8).map(|b| format!("{b:02x}")).collect(),
        provider_registry_generation: prov.provider_registry_generation,
        embedding_column: req.embedding_column.clone(),
    };

    let (columns, rows) = hydrate_retrieve_hits(db, &req.table, &retrieved.hits)?;
    Ok(SqlResult {
        columns,
        rows,
        row_count: retrieved.hits.len(),
        truncated: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
        statement_kind: "retrieve_text".into(),
        search_mode: Some("native_retrieve_text".into()),
        provenance: Some(provenance),
    })
}

fn stamp_embedding_source(
    db: &DbSession,
    table: &str,
    emb_col: &str,
    embeddings: &EmbeddingHub,
    provider_id: Option<&str>,
) -> AppResult<()> {
    let source = embeddings.configured_source(provider_id);
    let unchanged = {
        let handle = db.database.table(table).map_err(AppError::db)?;
        let guard = handle.lock();
        guard
            .schema()
            .columns
            .iter()
            .find(|c| c.name == emb_col)
            .and_then(|col| col.embedding_source.as_ref())
            == Some(&source)
    };
    if unchanged {
        return Ok(());
    }
    db.database
        .alter_column(table, emb_col, AlterColumn::set_embedding_source(source))
        .map_err(AppError::db)?;
    Ok(())
}

fn bind_search_provider(db: &DbSession, req: &mut SemanticSearchRequest) -> AppResult<()> {
    let handle = db.database.table(&req.table).map_err(AppError::db)?;
    let guard = handle.lock();
    let source = guard
        .schema()
        .columns
        .iter()
        .find(|column| column.name == req.embedding_column)
        .and_then(|column| column.embedding_source.clone());
    drop(guard);

    let recorded = match source.as_ref() {
        Some(EmbeddingSource::LocalModel { model_id, .. })
            if model_id == crate::embeddings::DEFAULT_MODEL_ID =>
        {
            Some(DEFAULT_PROVIDER_ID)
        }
        Some(source) => source.provider_id(),
        None => None,
    };
    match (req.provider_id.as_deref(), recorded) {
        (Some(requested), Some(recorded)) if requested != recorded => {
            Err(AppError::Embedding(format!(
                "embedding provider `{requested}` does not match `{recorded}` recorded on {}.{}",
                req.table, req.embedding_column
            )))
        }
        (None, Some(recorded)) => {
            req.provider_id = Some(recorded.to_string());
            Ok(())
        }
        (None, None) => Err(AppError::Embedding(format!(
            "{}.{} has no recorded embedding provider; pass providerId/provider_id explicitly or re-embed it",
            req.table, req.embedding_column
        ))),
        _ => Ok(()),
    }
}

fn embedding_column_id(db: &DbSession, table: &str, emb_col: &str) -> AppResult<u16> {
    let handle = db.database.table(table).map_err(AppError::db)?;
    let guard = handle.lock();
    guard
        .schema()
        .columns
        .iter()
        .find(|c| c.name == emb_col)
        .map(|c| c.id)
        .ok_or_else(|| {
            AppError::msg(format!(
                "embedding column `{emb_col}` not found on `{table}`"
            ))
        })
}

fn hydrate_retrieve_hits(
    db: &DbSession,
    table: &str,
    hits: &[mongreldb_core::query::RetrieverHit],
) -> AppResult<(Vec<String>, Vec<Vec<serde_json::Value>>)> {
    let handle = db.database.table(table).map_err(AppError::db)?;
    let guard = handle.lock();
    let schema = guard.schema().clone();
    let snapshot = guard.snapshot();

    let col_meta: Vec<(u16, String)> = schema
        .columns
        .iter()
        .filter(|c| !matches!(c.ty, TypeId::Embedding { .. }))
        .take(10)
        .map(|c| (c.id, c.name.clone()))
        .collect();
    // Score metadata first so ranking is obvious in the Hits table.
    let mut columns = vec![
        "rank".into(),
        "score_kind".into(),
        "score".into(),
        "row_id".into(),
    ];
    for (_, name) in &col_meta {
        columns.push(name.clone());
    }

    let mut rows = Vec::with_capacity(hits.len());
    for hit in hits {
        let (score_kind, score_value) = match hit.score {
            mongreldb_core::query::RetrieverScore::AnnHammingDistance(d) => {
                ("ann_hamming_distance", f64::from(d))
            }
            mongreldb_core::query::RetrieverScore::AnnCosineDistance(d) => {
                ("ann_cosine_distance", f64::from(d))
            }
            mongreldb_core::query::RetrieverScore::SparseDotProduct(v) => ("sparse_dot_product", v),
            mongreldb_core::query::RetrieverScore::MinHashEstimatedJaccard(v) => {
                ("minhash_estimated_jaccard", f64::from(v))
            }
            mongreldb_core::query::RetrieverScore::Bm25(v) => ("bm25", v),
        };
        let mut row = vec![
            serde_json::json!(hit.rank),
            serde_json::json!(score_kind),
            serde_json::json!(score_value),
            crate::db::sql::json_u64(hit.row_id.0),
        ];
        if let Some(core_row) = guard.get(hit.row_id, snapshot) {
            for (id, _) in &col_meta {
                let cell = core_row
                    .columns
                    .get(id)
                    .map(core_value_json)
                    .unwrap_or(serde_json::Value::Null);
                row.push(cell);
            }
        } else {
            for _ in &col_meta {
                row.push(serde_json::Value::Null);
            }
        }
        rows.push(row);
    }
    Ok((columns, rows))
}

fn core_value_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::json!(b),
        Value::Int64(n) => crate::db::sql::json_i64(*n),
        Value::Float64(f) => serde_json::json!(f),
        Value::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => serde_json::json!(s),
            Err(_) => serde_json::json!(format!(
                "\\x{}",
                b.iter().map(|x| format!("{x:02x}")).collect::<String>()
            )),
        },
        Value::Embedding(e) => serde_json::json!(format!("[{}d embedding]", e.len())),
        Value::GeneratedEmbedding(e) => {
            serde_json::json!(format!("[{}d generated embedding]", e.vector.len()))
        }
        Value::Decimal(d) => serde_json::json!(d.to_string()),
        Value::Interval {
            months,
            days,
            nanos,
        } => {
            serde_json::json!(format!("interval({months}m {days}d {nanos}ns)"))
        }
        Value::Uuid(u) => {
            let s = format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
                u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
            );
            serde_json::json!(s)
        }
        Value::Json(b) => match std::str::from_utf8(b) {
            Ok(s) => serde_json::from_str(s).unwrap_or_else(|_| serde_json::json!(s)),
            Err(_) => serde_json::Value::Null,
        },
    }
}

/// Direct BM25 retrieval through the database-level authorized search path
/// (enforcing column grants, RLS, masking, and single-snapshot consistency),
/// with schema-aware SQL projection for server connections.
pub async fn bm25_search_on_connection(
    db: &crate::db::connection::SharedConnection,
    req: Bm25SearchRequest,
) -> AppResult<SqlResult> {
    let started = std::time::Instant::now();
    let k = req.k.unwrap_or(5).clamp(1, 100);
    enum Bm25Target {
        Direct(DbSession),
        Server(mongreldb_client::MongrelClient),
    }
    let target = {
        let guard = db.read();
        let conn = guard.as_ref().ok_or(AppError::NoDatabase)?;
        match conn {
            crate::db::connection::Connection::Direct(d) => Bm25Target::Direct(DbSession {
                path: d.path.clone(),
                database: std::sync::Arc::clone(&d.database),
                session: std::sync::Arc::clone(&d.session),
                opened_at: d.opened_at,
                credentials_required: d.credentials_required,
            }),
            crate::db::connection::Connection::Server(s) => Bm25Target::Server(s.client.clone()),
        }
    };

    if let Bm25Target::Direct(direct) = target {
        let principal = direct.database.principal_snapshot();
        const MAX_SCHEMA_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_SCHEMA_ATTEMPTS {
            let (expected_schema_id, column_id, projection_ids) = {
                let handle = direct.database.table(&req.table).map_err(AppError::db)?;
                let guard = handle.lock();
                let schema = guard.schema();
                let column_id = schema
                    .columns
                    .iter()
                    .find(|c| c.name == req.column)
                    .map(|c| c.id)
                    .ok_or_else(|| {
                        AppError::msg(format!(
                            "column `{}` not found on `{}`",
                            req.column, req.table
                        ))
                    })?;
                let projection_ids = select_direct_bm25_projection(
                    &direct.database,
                    &req.table,
                    schema,
                    column_id,
                    principal.as_ref(),
                );
                (schema.schema_id, column_id, projection_ids)
            };
            let request = mongreldb_core::query::SearchRequest {
                must: Vec::new(),
                retrievers: vec![mongreldb_core::query::NamedRetriever {
                    name: "bm25".into(),
                    weight: 1.0,
                    retriever: mongreldb_core::query::Retriever::Bm25 {
                        column_id,
                        query: req.query.clone(),
                        k,
                    },
                }],
                fusion: mongreldb_core::query::Fusion::ReciprocalRank { constant: 60 },
                rerank: None,
                limit: k,
                projection: Some(projection_ids.clone()),
            };
            let (hits, observed_schema) = direct
                .database
                .search_for_current_principal_with_schema(&req.table, &request)
                .map_err(AppError::db)?;
            if observed_schema.schema_id != expected_schema_id && attempt + 1 < MAX_SCHEMA_ATTEMPTS
            {
                continue;
            }
            let projection_meta = projection_meta_from_schema(&observed_schema, &projection_ids);
            let (columns, rows) = format_authorized_search_hits(&projection_meta, &hits);
            return Ok(SqlResult {
                row_count: rows.len(),
                columns,
                rows,
                truncated: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                statement_kind: "bm25_search".into(),
                search_mode: Some("native_bm25".into()),
                provenance: None,
            });
        }
        unreachable!("loop always returns on the final attempt");
    }

    let Bm25Target::Server(client) = target else {
        unreachable!("Direct branch returned above");
    };
    let table_for_schema = req.table.clone();
    let column_for_schema = req.column.clone();
    let schema_client = client.clone();
    let projection =
        tokio::task::spawn_blocking(move || match schema_client.kit_schema(&table_for_schema) {
            Ok(schema) => server_bm25_projection(&schema, &column_for_schema),
            Err(_) => column_for_schema,
        })
        .await
        .map_err(|e| AppError::msg(format!("schema task failed: {e}")))?;

    let payload = serde_json::json!({
        "retrievers": [{
            "name": "bm25",
            "bm25": { "column": req.column, "query": req.query, "k": k }
        }],
        "limit": k
    });
    let build_sql = |proj: &str| {
        format!(
            "SELECT * FROM hybrid_search_scored('{}','{}','{}')",
            req.table.replace('\'', "''"),
            payload.to_string().replace('\'', "''"),
            proj.replace('\'', "''"),
        )
    };
    let primary_work = {
        let guard = db.read();
        let conn = guard.as_ref().ok_or(AppError::NoDatabase)?;
        conn.sql_work(SqlRequest {
            sql: build_sql(&projection),
            max_rows: Some(k),
        })?
    };
    let mut raw = match primary_work.run().await {
        Ok(res) => res,
        Err(first_err) if projection != req.column => {
            let fallback_work = {
                let guard = db.read();
                let conn = guard.as_ref().ok_or(AppError::NoDatabase)?;
                conn.sql_work(SqlRequest {
                    sql: build_sql(&req.column),
                    max_rows: Some(k),
                })?
            };
            fallback_work.run().await.map_err(|_| first_err)?
        }
        Err(err) => return Err(err),
    };
    raw.search_mode = Some("sql_bm25".into());
    raw.statement_kind = "bm25_search".into();
    Ok(raw)
}

fn select_direct_bm25_projection(
    database: &mongreldb_core::Database,
    table: &str,
    schema: &mongreldb_core::schema::Schema,
    search_column_id: u16,
    principal: Option<&mongreldb_core::auth::Principal>,
) -> Vec<u16> {
    let allowed: Vec<&mongreldb_core::schema::ColumnDef> = schema
        .columns
        .iter()
        .filter(|c| !matches!(c.ty, TypeId::Embedding { .. }))
        .filter(|c| {
            c.id == search_column_id
                || database
                    .require_columns_for(
                        table,
                        mongreldb_core::auth::ColumnOperation::Select,
                        &[c.id],
                        principal,
                    )
                    .is_ok()
        })
        .collect();
    let mut selected_ids: Vec<u16> = Vec::new();
    for c in &allowed {
        if c.flags.contains(ColumnFlags::PRIMARY_KEY) && !selected_ids.contains(&c.id) {
            selected_ids.push(c.id);
        }
    }
    if allowed.iter().any(|c| c.id == search_column_id) && !selected_ids.contains(&search_column_id)
    {
        selected_ids.push(search_column_id);
    }
    for c in &allowed {
        if selected_ids.len() >= 10 {
            break;
        }
        if !selected_ids.contains(&c.id) {
            selected_ids.push(c.id);
        }
    }
    // Emit chosen column IDs in table schema order.
    allowed
        .into_iter()
        .filter(|c| selected_ids.contains(&c.id))
        .map(|c| c.id)
        .collect()
}

/// Resolve output column labels for projected IDs from the exact table schema
/// observed on the authorized search read generation.
fn projection_meta_from_schema(
    schema: &mongreldb_core::schema::Schema,
    projection_ids: &[u16],
) -> Vec<(u16, String)> {
    projection_ids
        .iter()
        .filter_map(|id| {
            schema
                .columns
                .iter()
                .find(|c| c.id == *id)
                .map(|c| (c.id, c.name.clone()))
        })
        .collect()
}

fn format_authorized_search_hits(
    col_meta: &[(u16, String)],
    hits: &[mongreldb_core::query::SearchHit],
) -> (Vec<String>, Vec<Vec<serde_json::Value>>) {
    let mut columns = vec![
        "rank".into(),
        "score_kind".into(),
        "score".into(),
        "row_id".into(),
    ];
    for (_, name) in col_meta {
        columns.push(name.clone());
    }
    let mut rows = Vec::with_capacity(hits.len());
    for hit in hits {
        let (score_kind, score_value) = hit
            .components
            .first()
            .map(|c| match c.raw_score {
                mongreldb_core::query::RetrieverScore::AnnHammingDistance(d) => {
                    ("ann_hamming_distance", f64::from(d))
                }
                mongreldb_core::query::RetrieverScore::AnnCosineDistance(d) => {
                    ("ann_cosine_distance", f64::from(d))
                }
                mongreldb_core::query::RetrieverScore::SparseDotProduct(v) => {
                    ("sparse_dot_product", v)
                }
                mongreldb_core::query::RetrieverScore::MinHashEstimatedJaccard(v) => {
                    ("minhash_estimated_jaccard", f64::from(v))
                }
                mongreldb_core::query::RetrieverScore::Bm25(v) => ("bm25", v),
            })
            .unwrap_or(("fused", hit.final_score));
        let mut row = vec![
            serde_json::json!(hit.final_rank),
            serde_json::json!(score_kind),
            serde_json::json!(score_value),
            crate::db::sql::json_u64(hit.row_id.0),
        ];
        for (id, _) in col_meta {
            let cell = hit
                .cells
                .iter()
                .find(|(cid, _)| cid == id)
                .map(|(_, v)| core_value_json(v))
                .unwrap_or(serde_json::Value::Null);
            row.push(cell);
        }
        rows.push(row);
    }
    (columns, rows)
}

fn server_bm25_projection(
    schema: &mongreldb_client::TableSchemaInfo,
    search_column: &str,
) -> String {
    server_table_projection(schema, Some(search_column))
}

fn server_table_projection(
    schema: &mongreldb_client::TableSchemaInfo,
    priority_column: Option<&str>,
) -> String {
    let mut cols: Vec<String> = Vec::new();
    let is_embedding = |ty: &str| ty.to_ascii_lowercase().contains("embedding");
    for col in &schema.columns {
        if col.primary_key && !is_embedding(&col.ty) && !cols.contains(&col.name) {
            cols.push(col.name.clone());
        }
    }
    if let Some(search_column) = priority_column {
        if let Some(col) = schema.columns.iter().find(|c| c.name == search_column) {
            if !cols.contains(&col.name) {
                cols.push(col.name.clone());
            }
        }
    }
    for col in &schema.columns {
        if cols.len() >= 8 {
            break;
        }
        if !is_embedding(&col.ty) && !cols.contains(&col.name) {
            cols.push(col.name.clone());
        }
    }
    if cols.is_empty() {
        priority_column.unwrap_or("id").to_string()
    } else {
        cols.join(",")
    }
}

/// Shared path for Tauri commands and MCP: Direct → full `semantic_search`;
/// Server → same SQL plan via HTTP `sql_work`.
pub async fn semantic_search_on_connection(
    db: &crate::db::connection::SharedConnection,
    embeddings: &EmbeddingHub,
    req: SemanticSearchRequest,
) -> AppResult<crate::models::SqlResult> {
    // Prefer direct: clone session handles under the lock, then run unlocked.
    enum SemanticTarget {
        Direct(DbSession),
        Server(mongreldb_client::MongrelClient),
    }
    let target = {
        let guard = db.read();
        let conn = guard.as_ref().ok_or(AppError::NoDatabase)?;
        match conn {
            crate::db::connection::Connection::Direct(d) => SemanticTarget::Direct(DbSession {
                path: d.path.clone(),
                database: std::sync::Arc::clone(&d.database),
                session: std::sync::Arc::clone(&d.session),
                opened_at: d.opened_at,
                credentials_required: d.credentials_required,
            }),
            crate::db::connection::Connection::Server(s) => {
                SemanticTarget::Server(s.client.clone())
            }
        }
    };

    if let SemanticTarget::Direct(direct) = target {
        return semantic_search(&direct, embeddings, req).await;
    }

    let SemanticTarget::Server(client) = target else {
        unreachable!("Direct branch returned above");
    };
    // Server: same SQL semantics (exact_rerank → ann_search_exact), resolving
    // schema projection when none was specified instead of assuming `id`.
    let proj_cols = match req.projection.as_deref() {
        Some(p) if !p.is_empty() && p != "*" => p.to_string(),
        _ => {
            let table_for_schema = req.table.clone();
            tokio::task::spawn_blocking(move || match client.kit_schema(&table_for_schema) {
                Ok(schema) => server_table_projection(&schema, None),
                Err(_) => "id".into(),
            })
            .await
            .map_err(|e| AppError::msg(format!("schema task failed: {e}")))?
        }
    };
    let (k, primary_sql, fallback_sql) = plan_semantic_search(embeddings, &req, &proj_cols)?;
    let (primary, fallback) = {
        let guard = db.read();
        let conn = guard.as_ref().ok_or(AppError::NoDatabase)?;
        (
            conn.sql_work(SqlRequest {
                sql: primary_sql,
                max_rows: Some(k),
            })?,
            conn.sql_work(SqlRequest {
                sql: fallback_sql,
                max_rows: Some(k),
            })?,
        )
    };
    let raw = match primary.run().await {
        Ok(r) => r,
        Err(e1) => fallback
            .run()
            .await
            .map_err(|e2| AppError::sql(format!("semantic search failed: {e1}; fallback: {e2}")))?,
    };
    let mut raw = apply_min_score(raw, req.min_score);
    raw.search_mode = Some("sql_ann_exact".into());
    Ok(raw)
}

fn guess_projection(db: &DbSession, table: &str) -> String {
    let Ok(handle) = db.database.table(table) else {
        return "id".into();
    };
    let guard = handle.lock();
    let names: Vec<String> = guard
        .schema()
        .columns
        .iter()
        .filter(|c| !matches!(c.ty, TypeId::Embedding { .. }))
        .take(8)
        .map(|c| c.name.clone())
        .collect();
    if names.is_empty() {
        "id".into()
    } else {
        names.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mongreldb-viewer-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn installs_new_embedding_column_and_ann() {
        let root = temp_root("ann-install");
        let db = DbSession::create_demo(&root, false).expect("demo");
        let request = serde_json::from_value(serde_json::json!({
            "table": "documents",
            "embeddingColumn": "embedding",
            "dimension": 384
        }))
        .expect("request");

        let result = install_dense_ann(&db, &EmbeddingHub::default(), request)
            .await
            .expect("install");
        assert_eq!(result.embedding_column, "embedding");
        let handle = db.database.table("documents").expect("documents");
        let schema = handle.lock().schema().clone();
        let embedding = schema
            .columns
            .iter()
            .find(|column| column.name == "embedding")
            .expect("embedding column");
        assert!(
            schema
                .indexes
                .iter()
                .any(|index| index.kind == IndexKind::Ann && index.column_id == embedding.id),
            "ANN index"
        );
        drop(handle);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn backfill_limit_fails_before_schema_change() {
        let root = temp_root("ann-limit");
        let db = DbSession::create_demo(&root, false).expect("demo");
        let request = InstallAnnRequest {
            table: "documents".into(),
            embedding_column: Some("embedding".into()),
            dimension: Some(384),
            source_text_column: Some("body".into()),
            provider_id: None,
            index_name: None,
            m: None,
            ef_construction: None,
            ef_search: None,
            backfill_limit: Some(1),
            quantization: None,
            algorithm: None,
            product_num_subvectors: None,
            product_bits: None,
            diskann_r: None,
            diskann_l: None,
            diskann_beam_width: None,
            ivf_nlist: None,
            ivf_nprobe: None,
            rebuild: None,
        };

        let error = install_dense_ann(&db, &EmbeddingHub::default(), request)
            .await
            .expect_err("limit must fail");
        assert!(error.to_string().contains("backfillLimit 1"));
        let handle = db.database.table("documents").expect("documents");
        assert!(
            handle
                .lock()
                .schema()
                .columns
                .iter()
                .all(|column| column.name != "embedding"),
            "failed preflight must not alter schema"
        );
        drop(handle);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn supplied_vectors_need_explicit_provider_without_relabeling() {
        let root = temp_root("ann-source");
        let db = DbSession::create_demo(&root, false).expect("demo");
        db.database
            .add_column(
                "documents",
                "embedding",
                TypeId::Embedding { dim: 384 },
                ColumnFlags::empty().with(ColumnFlags::NULLABLE),
                None,
            )
            .expect("embedding column");
        db.database
            .alter_column(
                "documents",
                "embedding",
                AlterColumn::set_embedding_source(EmbeddingSource::SuppliedByApplication),
            )
            .expect("source");
        let mut request = SemanticSearchRequest {
            table: "documents".into(),
            embedding_column: "embedding".into(),
            query: "test".into(),
            k: None,
            provider_id: None,
            projection: None,
            exact_rerank: None,
            min_score: None,
        };

        assert!(bind_search_provider(&db, &mut request).is_err());
        request.provider_id = Some(DEFAULT_PROVIDER_ID.into());
        bind_search_provider(&db, &mut request).expect("explicit provider");
        let handle = db.database.table("documents").expect("documents");
        let source = handle
            .lock()
            .schema()
            .columns
            .iter()
            .find(|column| column.name == "embedding")
            .and_then(|column| column.embedding_source.clone());
        assert_eq!(source, Some(EmbeddingSource::SuppliedByApplication));
        drop(handle);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bm25_search_ranks_text_hits() {
        let root = temp_root("bm25-search");
        let db = DbSession::open(
            &root,
            None,
            None,
            None,
            crate::db::session::OpenMode::Create,
        )
        .expect("create");
        crate::db::sql::run_sql(
            &db,
            SqlRequest {
                sql: "CREATE TABLE docs (id BIGINT PRIMARY KEY, body TEXT)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create table");
        crate::db::sql::run_sql(
            &db,
            SqlRequest {
                sql: "CREATE INDEX docs_body ON docs USING bm25 (body)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create bm25");
        crate::db::sql::run_sql(
            &db,
            SqlRequest {
                sql: "INSERT INTO docs (id, body) VALUES (1, 'portfolio losses after earnings'), (2, 'sunny weather and travel plans')".into(),
                max_rows: None,
            },
        )
        .await
        .expect("insert");
        let shared = std::sync::Arc::new(parking_lot::RwLock::new(Some(
            crate::db::connection::Connection::Direct(db),
        )));
        let result = bm25_search_on_connection(
            &shared,
            Bm25SearchRequest {
                table: "docs".into(),
                column: "body".into(),
                query: "portfolio".into(),
                k: Some(2),
            },
        )
        .await
        .expect("bm25 search");
        assert_eq!(result.search_mode.as_deref(), Some("native_bm25"));
        assert!(result.row_count >= 1, "expected BM25 hits, got {result:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bm25_direct_search_enforces_rls_and_column_masking() {
        let root = temp_root("bm25-auth-rls-mask");
        let admin = DbSession::open(
            &root,
            None,
            None,
            None,
            crate::db::session::OpenMode::Create,
        )
        .expect("create");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE TABLE docs (doc_id BIGINT PRIMARY KEY, owner TEXT, body TEXT, secret TEXT)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create table");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE INDEX docs_body ON docs USING bm25 (body)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create bm25");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "INSERT INTO docs (doc_id, owner, body, secret) VALUES \
                      (1, 'alice', 'portfolio losses after earnings', 'alice-secret'), \
                      (2, 'bob', 'portfolio losses in secret memo', 'bob-secret')"
                    .into(),
                max_rows: None,
            },
        )
        .await
        .expect("insert");
        admin
            .database
            .enable_auth("admin", "admin-pass-123")
            .expect("enable auth");
        admin
            .database
            .create_user("alice", "alice-pass-123")
            .expect("create alice");
        admin.database.create_role("reader").expect("create role");
        admin
            .database
            .grant_permission(
                "reader",
                mongreldb_core::auth::Permission::Select {
                    table: "docs".into(),
                },
            )
            .expect("grant select");
        admin
            .database
            .grant_role("alice", "reader")
            .expect("grant role");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE POLICY docs_owner ON docs FOR SELECT USING (owner = 'alice')".into(),
                max_rows: None,
            },
        )
        .await
        .expect("rls policy");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "ALTER TABLE docs ENABLE ROW LEVEL SECURITY".into(),
                max_rows: None,
            },
        )
        .await
        .expect("enable rls");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE MASK mask_secret ON docs(secret) USING REDACT '[REDACTED]' EXCEPT (admin)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("mask");
        drop(admin);

        let alice = DbSession::open(
            &root,
            Some("alice"),
            Some("alice-pass-123"),
            None,
            crate::db::session::OpenMode::Open,
        )
        .expect("open alice");
        let shared = std::sync::Arc::new(parking_lot::RwLock::new(Some(
            crate::db::connection::Connection::Direct(alice),
        )));
        let result = bm25_search_on_connection(
            &shared,
            Bm25SearchRequest {
                table: "docs".into(),
                column: "body".into(),
                query: "portfolio".into(),
                k: Some(5),
            },
        )
        .await
        .expect("authorized bm25 search");
        assert_eq!(result.row_count, 1, "RLS must filter bob's row: {result:?}");
        let doc_id_idx = result
            .columns
            .iter()
            .position(|c| c == "doc_id")
            .expect("doc_id col");
        let secret_idx = result
            .columns
            .iter()
            .position(|c| c == "secret")
            .expect("secret col");
        assert_eq!(result.rows[0][doc_id_idx], serde_json::json!(1));
        assert_eq!(
            result.rows[0][secret_idx],
            serde_json::json!("[REDACTED]"),
            "column mask must redact secret: {result:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bm25_direct_search_enforces_column_grants() {
        let root = temp_root("bm25-auth-col-grants");
        let admin = DbSession::open(
            &root,
            None,
            None,
            None,
            crate::db::session::OpenMode::Create,
        )
        .expect("create");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE TABLE docs (doc_id BIGINT PRIMARY KEY, body TEXT, secret TEXT)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create table");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "CREATE INDEX docs_body ON docs USING bm25 (body)".into(),
                max_rows: None,
            },
        )
        .await
        .expect("create bm25");
        crate::db::sql::run_sql(
            &admin,
            SqlRequest {
                sql: "INSERT INTO docs (doc_id, body, secret) VALUES (1, 'portfolio earnings', 'top-secret')".into(),
                max_rows: None,
            },
        )
        .await
        .expect("insert");
        admin
            .database
            .enable_auth("admin", "admin-pass-123")
            .expect("enable auth");
        admin
            .database
            .create_user("body_reader", "pass-123")
            .expect("create body_reader");
        admin
            .database
            .create_role("body_only")
            .expect("create role");
        admin
            .database
            .grant_permission(
                "body_only",
                mongreldb_core::auth::Permission::SelectColumns {
                    table: "docs".into(),
                    columns: vec!["doc_id".into(), "body".into()],
                },
            )
            .expect("grant partial columns");
        admin
            .database
            .grant_role("body_reader", "body_only")
            .expect("grant role");

        admin
            .database
            .create_user("id_reader", "pass-123")
            .expect("create id_reader");
        admin
            .database
            .create_role("id_only")
            .expect("create id_only");
        admin
            .database
            .grant_permission(
                "id_only",
                mongreldb_core::auth::Permission::SelectColumns {
                    table: "docs".into(),
                    columns: vec!["doc_id".into()],
                },
            )
            .expect("grant id only");
        admin
            .database
            .grant_role("id_reader", "id_only")
            .expect("grant role");
        drop(admin);

        // User with SelectColumns(doc_id, body) gets hits without `secret`.
        let reader = DbSession::open(
            &root,
            Some("body_reader"),
            Some("pass-123"),
            None,
            crate::db::session::OpenMode::Open,
        )
        .expect("open body_reader");
        let shared = std::sync::Arc::new(parking_lot::RwLock::new(Some(
            crate::db::connection::Connection::Direct(reader),
        )));
        let res = bm25_search_on_connection(
            &shared,
            Bm25SearchRequest {
                table: "docs".into(),
                column: "body".into(),
                query: "portfolio".into(),
                k: Some(5),
            },
        )
        .await
        .expect("permitted column bm25 search");
        assert_eq!(res.row_count, 1);
        assert!(res.columns.iter().any(|c| c == "doc_id"));
        assert!(res.columns.iter().any(|c| c == "body"));
        assert!(
            !res.columns.iter().any(|c| c == "secret"),
            "ungranted column must not be projected: {res:?}"
        );
        drop(shared);

        // User without Select on `body` must fail closed.
        let id_only = DbSession::open(
            &root,
            Some("id_reader"),
            Some("pass-123"),
            None,
            crate::db::session::OpenMode::Open,
        )
        .expect("open id_reader");
        let shared_denied = std::sync::Arc::new(parking_lot::RwLock::new(Some(
            crate::db::connection::Connection::Direct(id_only),
        )));
        let err = bm25_search_on_connection(
            &shared_denied,
            Bm25SearchRequest {
                table: "docs".into(),
                column: "body".into(),
                query: "portfolio".into(),
                k: Some(5),
            },
        )
        .await
        .expect_err("search on ungranted BM25 column must fail closed");
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("permission") || msg.contains("denied") || msg.contains("unauthorized"),
            "expected auth failure, got: {msg}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn server_bm25_projection_uses_actual_pk_and_columns_without_id() {
        let schema = mongreldb_client::TableSchemaInfo {
            schema_id: 1,
            columns: vec![
                mongreldb_client::ColumnMeta {
                    id: 1,
                    name: "doc_id".into(),
                    ty: "Int64".into(),
                    primary_key: true,
                    nullable: false,
                    auto_increment: false,
                    embedding_source: None,
                },
                mongreldb_client::ColumnMeta {
                    id: 2,
                    name: "embedding".into(),
                    ty: "Embedding(384)".into(),
                    primary_key: false,
                    nullable: true,
                    auto_increment: false,
                    embedding_source: None,
                },
                mongreldb_client::ColumnMeta {
                    id: 3,
                    name: "body".into(),
                    ty: "Bytes".into(),
                    primary_key: false,
                    nullable: false,
                    auto_increment: false,
                    embedding_source: None,
                },
            ],
            indexes: vec![],
            constraints: mongreldb_client::ConstraintMeta::default(),
        };
        let proj = server_bm25_projection(&schema, "body");
        assert_eq!(proj, "doc_id,body");
        assert!(!proj.split(',').any(|c| c == "id"));
    }

    #[test]
    fn projection_meta_uses_observed_schema_names_and_skips_dropped_columns() {
        let observed = mongreldb_core::schema::Schema {
            schema_id: 2,
            columns: vec![
                mongreldb_core::schema::ColumnDef {
                    id: 1,
                    name: "doc_id".into(),
                    ty: TypeId::Int64,
                    flags: ColumnFlags::empty().with(ColumnFlags::PRIMARY_KEY),
                    default_value: None,
                    embedding_source: None,
                },
                mongreldb_core::schema::ColumnDef {
                    id: 3,
                    name: "article_body".into(),
                    ty: TypeId::Bytes,
                    flags: ColumnFlags::empty(),
                    default_value: None,
                    embedding_source: None,
                },
            ],
            indexes: vec![],
            constraints: Default::default(),
            colocation: vec![],
            clustered: false,
        };
        // Column id 2 was dropped and column id 3 was renamed to `article_body`.
        let meta = projection_meta_from_schema(&observed, &[1, 2, 3]);
        assert_eq!(
            meta,
            vec![(1, "doc_id".to_string()), (3, "article_body".to_string())]
        );
    }
}

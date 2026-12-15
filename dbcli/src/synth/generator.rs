use crate::synth::copula::GaussianCopula;
use crate::synth::fk_pool::{value_key, FkPool, SelectionStrategy};
use crate::synth::model::TableModel;
use crate::synth::rules::{
    ColumnMode, PoolStrategy, SynthRules, TableRule, TableStrategy, ValuePool,
};
use rand::Rng;
use rand::SeedableRng;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::HashMap;

pub struct GeneratorConfig {
    pub rows_per_table: HashMap<String, usize>,
    pub seed: Option<u64>,
    pub enforce_min_max_values: bool,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            rows_per_table: HashMap::new(),
            seed: None,
            enforce_min_max_values: true,
        }
    }
}

#[derive(Debug)]
pub struct GeneratedData {
    pub tables: HashMap<String, Vec<Vec<Value>>>,
    pub columns: HashMap<String, Vec<String>>,
    pub dialect: String,
    pub schemas: HashMap<String, String>,
    /// Branch coverage after repair, one entry per `branches[]` rule.
    pub branches: Vec<BranchOutcome>,
    /// Sampled-vs-declared conformance of every `values` pool.
    pub value_pools: Vec<ValuePoolOutcome>,
    /// Non-fatal diagnostics emitted during generation (e.g. the unique
    /// truncation warning for modeled 1:1 relationships). Printed to stderr
    /// by the CLI runner; carried on the struct so tests can assert them.
    pub warnings: Vec<String>,
}

/// Absolute deviation allowed between a `values` pool's declared weights and
/// the shares actually generated (#76-C).
pub const VALUE_POOL_TOLERANCE: f64 = 0.05;

/// How well one weighted `values` pool reproduced its declared distribution.
#[derive(Debug, Clone)]
pub struct ValuePoolOutcome {
    pub table: String,
    pub column: String,
    /// Declared `(value, share)` pairs, normalised to sum to 1.
    pub declared: Vec<(String, f64)>,
    /// Shares actually present in the generated rows.
    pub actual: Vec<(String, f64)>,
    /// Largest absolute difference between the two.
    pub max_deviation: f64,
}

impl ValuePoolOutcome {
    /// `true` when the generated shares match the declared weights closely
    /// enough to stay quiet.
    pub fn is_within_tolerance(&self) -> bool {
        self.max_deviation <= VALUE_POOL_TOLERANCE
    }
}

/// Coverage state of one branch after the repair loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageStatus {
    /// Within `target_ratio ± tolerance`.
    Pass,
    /// Repaired as far as the rules allowed, but still off target.
    Warn,
    /// No row could be rewritten (misconfigured predicate or repair).
    Fail,
}

/// Result of measuring and repairing one `branches[]` rule.
#[derive(Debug, Clone)]
pub struct BranchOutcome {
    pub id: String,
    pub target_ratio: f64,
    pub actual_ratio: f64,
    pub status: CoverageStatus,
    /// Repair rounds executed (0 when the branch was already covered).
    pub rounds: usize,
    /// Rows rewritten across all rounds.
    pub flips: usize,
    /// Rows whose predicate could not be evaluated.
    pub failed_evaluations: usize,
}

struct RelPool {
    column: String,
    pool: FkPool,
    strategy: SelectionStrategy,
    unique: bool,
    pool_size: usize,
}

/// Per-column PII generation state (issue #71).
struct PiiPlan {
    provider: crate::synth::pii::PiiProvider,
    /// Region style for phone columns (issue #95); other providers ignore it.
    style: crate::synth::pii::PhoneStyle,
    /// Same observed value -> same fake value (derived from the placeholder
    /// level index, so nothing about the value is stored).
    stable: bool,
    /// Never emit the same fake value twice.
    unique: bool,
    rng: rand::rngs::StdRng,
    levels: HashMap<usize, String>,
    seen: std::collections::HashSet<String>,
}

impl PiiPlan {
    /// One fake value for `level`. A stable mapping derives it from the level so
    /// equal levels map to equal fakes; `unique` makes retries advance the seed
    /// (a fixed reseed would otherwise burn the budget on the same string) and
    /// turns exhaustion into an error instead of a silent duplicate.
    fn value(&mut self, level: Option<usize>, column_seed: u64) -> Result<String, String> {
        if self.stable {
            if let Some(cached) = level.and_then(|index| self.levels.get(&index)) {
                return Ok(cached.clone());
            }
        }
        for attempt in 0..64u64 {
            let candidate = if self.stable {
                let seed = column_seed
                    ^ (level.unwrap_or(0) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    ^ attempt.wrapping_mul(0x2545_F491_4F6C_DD1D);
                let mut level_rng = rand::rngs::StdRng::seed_from_u64(seed);
                crate::synth::pii::generate_value_with_style(
                    self.provider,
                    self.style,
                    &mut level_rng,
                )
            } else {
                crate::synth::pii::generate_value_with_style(
                    self.provider,
                    self.style,
                    &mut self.rng,
                )
            };
            if self.unique && !self.seen.insert(candidate.clone()) {
                continue;
            }
            if self.stable {
                if let Some(index) = level {
                    self.levels.insert(index, candidate.clone());
                }
            }
            return Ok(candidate);
        }
        Err(format!(
            "provider '{}' could not produce a unique value after 64 attempts",
            self.provider.as_str()
        ))
    }
}

/// Generate rows for every table in `rules`. Since #98, every export format
/// round-trips through `load` into a relational target, so `model.pk`
/// uniqueness is enforced on every path (issue #103): duplicated keys would
/// fail the load with `Duplicate entry` no matter the file format.
pub fn generate(
    models: &HashMap<String, TableModel>,
    rules: &SynthRules,
    config: &GeneratorConfig,
) -> Result<GeneratedData, String> {
    generate_with(models, rules, config, true)
}

/// Legacy name of [`generate`] (issue #82 kept the two paths apart; #103
/// merged them). Kept so existing callers and tests keep compiling.
#[deprecated(since = "0.5.6", note = "use `generate` (identical since #103)")]
pub fn generate_unique_primary_keys(
    models: &HashMap<String, TableModel>,
    rules: &SynthRules,
    config: &GeneratorConfig,
) -> Result<GeneratedData, String> {
    generate_with(models, rules, config, true)
}

fn generate_with(
    models: &HashMap<String, TableModel>,
    rules: &SynthRules,
    config: &GeneratorConfig,
    unique_primary_keys: bool,
) -> Result<GeneratedData, String> {
    let mut rng = if let Some(s) = config.seed {
        rand::rngs::StdRng::seed_from_u64(s)
    } else {
        rand::rngs::StdRng::from_entropy()
    };

    // Columns referenced by any relationship ("parent.col") must come out
    // unique per parent table: real referenced keys are PK/unique, and a
    // FK-enforced load of duplicated keys is impossible.
    let referenced_targets: std::collections::HashSet<String> = rules
        .tables
        .iter()
        .flat_map(|t| t.relationships.iter())
        .flat_map(|r| r.references.iter())
        .cloned()
        .collect();

    let table_order = crate::graph::topological_sort(
        &rules
            .tables
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<String>>(),
        &fk_edges(rules),
    )
    .map_err(|e| format!("cycle detected: {}", e))?;

    let mut tables: HashMap<String, Vec<Vec<Value>>> = HashMap::new();
    let mut branch_outcomes: Vec<BranchOutcome> = Vec::new();
    let mut value_pool_outcomes: Vec<ValuePoolOutcome> = Vec::new();
    let mut table_warnings: Vec<String> = Vec::new();
    let mut table_columns: HashMap<String, Vec<String>> = HashMap::new();
    let mut table_schemas: HashMap<String, String> = HashMap::new();
    let mut dialect = "mysql".to_string();

    // "table.column" -> 该列已生成的全部值；子表 FK 从这里采样，保证引用完整性
    let mut column_pools: HashMap<String, Vec<Value>> = HashMap::new();

    for table_name in &table_order {
        let model = models
            .get(table_name)
            .ok_or_else(|| format!("no model for table '{}'", table_name))?;

        let rule = rules
            .tables
            .iter()
            .find(|t| &t.name == table_name)
            .ok_or_else(|| format!("no rule for table '{}'", table_name))?;

        let mut row_count = config
            .rows_per_table
            .get(table_name)
            .copied()
            .or(rule.rows)
            .unwrap_or(100);

        let strategy = match rule.strategy {
            TableStrategy::Uniform => SelectionStrategy::Uniform,
            TableStrategy::Zipf => SelectionStrategy::Zipf,
            TableStrategy::Weighted => SelectionStrategy::Weighted,
        };

        let mut rel_pools =
            build_rel_pools(table_name, rule, &column_pools, models, strategy, row_count)?;

        // `cardinality: modeled` (issue #72) replaces the fixed row count and
        // the independent FK draw with one sampled count per parent key.
        let mut modeled_assignments: HashMap<String, Vec<Value>> = HashMap::new();
        {
            let modeled: Vec<&crate::synth::rules::Relationship> = rule
                .relationships
                .iter()
                .filter(|rel| rel.cardinality == crate::synth::rules::CardinalityMode::Modeled)
                .collect();
            if modeled.len() > 1 {
                return Err(format!(
                    "table '{}': only one relationship may use `cardinality: modeled` \
                     (multiple modeled relationships are not supported)",
                    table_name
                ));
            }
            if let Some(rel) = modeled.first() {
                let distribution = model.fk_cardinality.get(&rel.pk).ok_or_else(|| {
                    format!(
                        "table '{}' relationship '{}': `cardinality: modeled` needs a learned \
                         distribution in the child model; retrain with `synth train`",
                        table_name, rel.pk
                    )
                })?;
                let pool = rel_pools
                    .iter_mut()
                    .find(|pool| pool.column == rel.pk)
                    .ok_or_else(|| {
                        format!(
                            "table '{}' relationship '{}': no FK pool was built",
                            table_name, rel.pk
                        )
                    })?;
                let parent_values = pool.pool.distinct_values();
                if parent_values.is_empty() {
                    return Err(format!(
                        "table '{}' relationship '{}': modeled cardinality needs a non-empty \
                         parent key pool",
                        table_name, rel.pk
                    ));
                }
                let unique = pool.unique;
                if let Some(warning) = unique_truncation_warning(table_name, &rel.pk, distribution)
                {
                    eprintln!("warning: {warning}");
                    table_warnings.push(warning);
                }
                let mut assignments: Vec<Value> = Vec::new();
                for value in parent_values {
                    let sampled = distribution.sample_count(rng.gen::<f64>());
                    // A 1:1 relationship can only give a parent 0 or 1 child.
                    let count = if unique { sampled.min(1) } else { sampled };
                    assignments.extend(std::iter::repeat_n(value, count as usize));
                }
                if distribution.null_share > 0.0 && distribution.null_share < 1.0 {
                    let non_null = assignments.len() as f64;
                    let null_rows = (non_null * distribution.null_share
                        / (1.0 - distribution.null_share))
                        .round() as usize;
                    assignments.extend(std::iter::repeat_n(Value::Null, null_rows));
                }
                // Expanding counts parent by parent would put every child of a
                // parent in consecutive rows, a block structure the copula
                // never learned; shuffle so row order carries no signal.
                shuffle_in_place(&mut assignments, &mut rng);
                row_count = assignments.len();
                modeled_assignments.insert(rel.pk.clone(), assignments);
            }
        }

        let column_order = &model.copula.column_order;
        let copula = GaussianCopula::new(model.copula.correlation.clone())
            .map_err(|e| format!("table '{}': {}", table_name, e))?;

        // `mode: copula_conditional` replaces the plain draw: the pinned
        // columns take a fixed/range quantile and every other column is drawn
        // from the conditional distribution, so the learned correlation with
        // the pinned column survives.
        let pins = conditional_pins(table_name, rule, model, column_order, row_count, config)?;
        let uniform_samples = if pins.is_empty() {
            copula.sample(row_count, table_seed(config.seed, table_name))
        } else {
            copula
                .sample_with_fixed_uniform_rows(
                    row_count,
                    &pins,
                    table_seed(config.seed, table_name),
                )
                .map_err(|e| format!("table '{}': {}", table_name, e))?
        };
        let pinned_columns: std::collections::HashSet<usize> =
            pins.iter().map(|(index, _)| *index).collect();

        let null_rates: Vec<f64> = column_order
            .iter()
            .map(|col_name| {
                let is_referenced =
                    referenced_targets.contains(&format!("{}.{}", table_name, col_name));
                effective_null_rate(rule, model, table_name, col_name, is_referenced)
            })
            .collect();
        // Independent streams, built only when the effective rate is > 0 so
        // all-zero models keep the same copula/FK draws as before this change.
        let mut null_rngs: Vec<Option<rand::rngs::StdRng>> = column_order
            .iter()
            .zip(null_rates.iter())
            .map(|(col_name, rate)| {
                if *rate > 0.0 {
                    Some(column_null_rng(config.seed, table_name, col_name))
                } else {
                    None
                }
            })
            .collect();

        // PII columns are filled independently of the copula (issue #71).
        let mut pii_plans: Vec<Option<PiiPlan>> = column_order
            .iter()
            .map(|col_name| {
                let model_column = model.columns.get(col_name);
                let provider = model_column.and_then(|column| column.pii)?;
                let column_rule = rule.columns.get(col_name);
                Some(PiiPlan {
                    provider,
                    style: model_column
                        .and_then(|column| column.pii_phone_style)
                        .unwrap_or(crate::synth::pii::PhoneStyle::UsDefault),
                    stable: column_rule.is_some_and(|rule| rule.pii_stable_mapping),
                    unique: column_rule.is_some_and(|rule| rule.pii_unique),
                    rng: column_null_rng(config.seed, table_name, col_name),
                    levels: HashMap::new(),
                    seen: std::collections::HashSet::new(),
                })
            })
            .collect();

        let mut rows = Vec::with_capacity(row_count);

        for t in 0..row_count {
            let mut row = Vec::with_capacity(column_order.len());

            for (col_idx, col_name) in column_order.iter().enumerate() {
                if let Some(assignments) = modeled_assignments.get(col_name) {
                    row.push(assignments.get(t).cloned().unwrap_or(Value::Null));
                    continue;
                }
                if let Some(null_rng) = null_rngs[col_idx].as_mut() {
                    let u: f64 = null_rng.gen();
                    if u < null_rates[col_idx] {
                        row.push(Value::Null);
                        continue;
                    }
                }

                if let Some(rel) = rel_pools.iter_mut().find(|r| &r.column == col_name) {
                    let value = if rel.unique {
                        rel.pool
                            .sample_unique(rel.strategy, &mut rng)
                            .ok_or_else(|| {
                                format!(
                                    "table '{}': unique FK '{}' exhausted its parent pool \
                                 ({} parent rows); reduce this table's row count, raise the \
                                 parent table's row count, or set unique: false on this \
                                 relationship's pool_strategy",
                                    table_name, rel.column, rel.pool_size
                                )
                            })?
                    } else {
                        rel.pool.sample_one(rel.strategy, &mut rng).ok_or_else(|| {
                            format!(
                                "FK pool for '{}.{}' is empty; parent table generated no rows",
                                table_name, col_name
                            )
                        })?
                    };
                    row.push(value);
                    continue;
                }

                // PII fill runs after FK assignment so a relationship column is
                // never replaced by a fake (referential integrity wins).
                if let Some(plan) = pii_plans[col_idx].as_mut() {
                    let uniform = uniform_samples
                        .get(col_idx)
                        .and_then(|column| column.get(t))
                        .copied()
                        .unwrap_or(0.5);
                    let level = match model.columns.get(col_name).map(|column| &column.marginal) {
                        Some(crate::synth::marginal::Marginal::Categorical(params)) => {
                            Some(params.sample_index(uniform))
                        }
                        _ => None,
                    };
                    let seed = column_pii_seed(config.seed, table_name, col_name);
                    let value = plan.value(level, seed).map_err(|error| {
                        format!("table '{}' column '{}': {}", table_name, col_name, error)
                    })?;
                    row.push(Value::String(value));
                    continue;
                }

                let uniform_val = uniform_samples
                    .get(col_idx)
                    .and_then(|col| col.get(t))
                    .copied()
                    .unwrap_or(0.5);

                row.push(gen_column_value(
                    model.columns.get(col_name),
                    uniform_val,
                    // A conditional pin is an explicit user range: clipping it
                    // to the trained min/max would undo it.
                    config.enforce_min_max_values && !pinned_columns.contains(&col_idx),
                ));
            }

            rows.push(row);
        }

        // Referenced *key* columns (single-column PK or unique index) get
        // rejection-redraw until every value is distinct; a duplicated
        // parent key cannot be FK-loaded downstream. Ordinary referenced
        // columns keep their drawn values — nothing requires them to be
        // unique (issue #136).
        for (col_idx, col_name) in column_order.iter().enumerate() {
            if modeled_assignments.contains_key(col_name) {
                // The row count and the per-parent counts come from the learned
                // distribution; forcing uniqueness would destroy it.
                continue;
            }
            if !referenced_targets.contains(&format!("{}.{}", table_name, col_name))
                || !is_unique_key_column(model, col_name)
            {
                continue;
            }
            let column_model = model.columns.get(col_name);
            // A PII key redraws through its provider, so its placeholder
            // dictionary says nothing about the real value space.
            let pii_provider = column_model.and_then(|column| column.pii);
            // 该列同时是本表的 FK 列时，只能从父池重抽——从自身边际重抽
            // 会产生脱离父表值域的值，破坏引用完整性。
            let fk_pool_column = rel_pools
                .iter()
                .find(|r| &r.column == col_name)
                .map(|r| r.column.clone());
            if fk_pool_column.is_none() {
                if let Some(crate::synth::marginal::Marginal::Categorical(p)) = column_model
                    .filter(|_| pii_provider.is_none())
                    .map(|c| &c.marginal)
                {
                    if p.values.len() < row_count {
                        let max_rows = p.values.len();
                        return Err(format!(
                            "referenced column '{}.{}' has only {} categorical level(s) \
                             but {} rows are requested; unique values are impossible — \
                             set this table's rows to at most {} (rules.{}.rows) or \
                             reduce the global --rows",
                            table_name, col_name, max_rows, row_count, max_rows, table_name
                        ));
                    }
                }
                // Bounded numeric/datetime marginals: the on-grid capacity
                // inside [min, max] is the hard ceiling for unique values —
                // fail fast instead of spinning redraws (issue #136).
                if pii_provider.is_none() {
                    if let Some(domain) =
                        bounded_domain(model, col_name, config.enforce_min_max_values)
                    {
                        if domain.capacity < row_count {
                            return Err(format!(
                                "referenced column '{}.{}' can supply at most {} unique \
                                 value(s) inside its trained range but {} rows are \
                                 requested; unique parent keys are impossible — reduce \
                                 this table's rows (rules.{}.rows) or the global --rows, \
                                 or retrain with a larger train --sample to widen the \
                                 value space",
                                table_name, col_name, domain.capacity, row_count, table_name
                            ));
                        }
                    }
                }
            } else {
                let pool = rel_pools
                    .iter()
                    .find(|r| &r.column == col_name)
                    .expect("fk_pool_column implies a rel pool");
                if pool.pool.distinct_len() < row_count {
                    let max_rows = pool.pool.distinct_len();
                    return Err(format!(
                        "referenced FK column '{}.{}' draws from a pool of {} distinct \
                         value(s) but {} rows are requested; unique values are impossible — \
                         set this table's rows to at most {} (rules.{}.rows) or \
                         reduce the global --rows",
                        table_name, col_name, max_rows, row_count, max_rows, table_name
                    ));
                }
            }
            let fk_pool_values = fk_pool_column.as_ref().and_then(|_| {
                rel_pools
                    .iter()
                    .find(|r| &r.column == col_name)
                    .map(|r| r.pool.distinct_values())
            });
            let mut fill = uniqueness_fill(
                column_model,
                fk_pool_values,
                model,
                col_name,
                config.enforce_min_max_values,
            );
            let mut redraw_limit = 1_000usize;
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for row in &mut rows {
                let current = &mut row[col_idx];
                if seen.insert(current.to_string()) {
                    continue;
                }
                let mut attempts = 0usize;
                loop {
                    attempts += 1;
                    let candidate = if fk_pool_column.is_some() {
                        rel_pools
                            .iter_mut()
                            .find(|r| &r.column == col_name)
                            .and_then(|r| r.pool.sample_one(r.strategy, &mut rng))
                            .unwrap_or_else(|| current.clone())
                    } else if let Some(provider) = pii_provider {
                        let style = column_model
                            .and_then(|c| c.pii_phone_style)
                            .unwrap_or(crate::synth::pii::PhoneStyle::UsDefault);
                        Value::String(crate::synth::pii::generate_value_with_style(
                            provider, style, &mut rng,
                        ))
                    } else {
                        gen_column_value(
                            column_model,
                            rng.gen::<f64>(),
                            config.enforce_min_max_values,
                        )
                    };
                    if seen.insert(candidate.to_string()) {
                        *current = candidate;
                        break;
                    }
                    if attempts >= redraw_limit {
                        // Marginal redraws are not converging; hand out the
                        // next unused value from the enumerable domain
                        // (categorical levels, FK pool, bounded min/max
                        // grid) instead of burning the whole budget
                        // (issue #136). Once the fill engages the marginal
                        // has proven unable to help, so later duplicates
                        // only get a short redraw window.
                        if let Some(value) = fill.as_mut().and_then(|f| f.next_unseen(&mut seen)) {
                            *current = value;
                            redraw_limit = 32;
                            break;
                        }
                        if attempts >= 10_000 {
                            return Err(format!(
                                "referenced column '{}.{}' exhausted its value space after \
                                 {attempts} redraws; duplicated parent keys cannot satisfy an \
                                 FK-enforced load — reduce this table's rows (rules.{}.rows or \
                                 the global --rows) or retrain with a larger train --sample to \
                                 widen the learned value space",
                                table_name, col_name, table_name
                            ));
                        }
                    }
                }
            }
        }

        // Issue #82: for the SQL export, `model.pk` is a real primary key even
        // when no other table references it, so duplicated values cannot be
        // inserted back. Enforced on the copula-generated values only; the
        // explicit column-level overrides and branch repair below run later and
        // are the user's choice.
        if unique_primary_keys {
            enforce_primary_key_uniqueness(
                &mut rows,
                &PkGuard {
                    table_name,
                    model,
                    rule,
                    column_order,
                    config,
                },
                &mut rel_pools,
                &mut rng,
            )?;
        }

        // Phase 4 (plan §1): column-level fixed / values / fixed_range
        // overrides run after copula/marginal, FK and NULL injection.
        apply_column_value_overrides(
            &mut rows,
            table_name,
            rule,
            model,
            column_order,
            config,
            &referenced_targets,
        )?;

        // Phase 5 (plan §1): derived columns run last, over the values every
        // earlier phase produced. Parents run before children (topological
        // order), so their finished rows double as the #117 cross-table
        // snapshot source; only tables a relationship derive reads are passed.
        let parent_snapshots: Vec<ParentTableSnapshot<'_>> = rule
            .relationships
            .iter()
            .filter(|rel| !rel.derive.is_empty())
            .filter_map(|rel| {
                rel.references.first().and_then(|reference| {
                    reference
                        .split_once('.')
                        .map(|(parent_table, _)| ParentTableSnapshot {
                            table: parent_table,
                            rows: tables.get(parent_table).map(Vec::as_slice).unwrap_or(&[]),
                            column_order: table_columns
                                .get(parent_table)
                                .map(|columns| columns.as_slice())
                                .unwrap_or(&[]),
                        })
                })
            })
            .collect();
        apply_derive_rules(
            &mut rows,
            table_name,
            rule,
            model,
            column_order,
            &referenced_targets,
            &parent_snapshots,
        )?;

        value_pool_outcomes.extend(check_value_pools(
            &rows,
            table_name,
            rule,
            model,
            column_order,
        ));

        // Phase 6 (plan §1): branch coverage repair, restricted to the
        // flippable columns (never FK, referenced, derived or pinned).
        branch_outcomes.extend(apply_branch_repair(
            &mut rows,
            table_name,
            rule,
            model,
            column_order,
            &referenced_targets,
            &parent_snapshots,
        )?);

        for (col_idx, col_name) in column_order.iter().enumerate() {
            let values: Vec<Value> = rows
                .iter()
                .filter_map(|r| r.get(col_idx).cloned())
                .collect();
            column_pools.insert(format!("{}.{}", table_name, col_name), values);
        }

        table_columns.insert(table_name.clone(), column_order.clone());
        if let Some(schema) = model.schema.as_ref().filter(|s| !s.is_empty()) {
            table_schemas.insert(table_name.clone(), schema.clone());
        }
        if model.dialect != "test" {
            dialect = model.dialect.clone();
        }
        tables.insert(table_name.clone(), rows);
    }

    Ok(GeneratedData {
        tables,
        columns: table_columns,
        dialect,
        schemas: table_schemas,
        branches: branch_outcomes,
        value_pools: value_pool_outcomes,
        warnings: table_warnings,
    })
}

/// Per-table inputs the primary-key uniqueness pass needs, grouped so the
/// entry point stays under clippy's argument limit.
struct PkGuard<'a> {
    table_name: &'a str,
    model: &'a TableModel,
    rule: &'a TableRule,
    column_order: &'a [String],
    config: &'a GeneratorConfig,
}

/// True when a primary-key column cannot supply a fresh value, so uniqueness
/// is not enforceable here:
/// - a `fixed` / `values` / `fixed_range` override is the user's explicit
///   choice and wins over the primary-key contract (existing behaviour);
/// - the column is a relationship pk (a foreign key child), whose uniqueness
///   is governed by the pool strategy and referential integrity;
/// - a zero-variance model (`min == max`) has no value space to redraw from.
fn pk_column_is_frozen(guard: &PkGuard, column: &str) -> bool {
    if guard
        .rule
        .columns
        .get(column)
        .is_some_and(|c| c.has_column_override())
    {
        return true;
    }
    if guard.rule.relationships.iter().any(|r| r.pk == column) {
        return true;
    }
    guard
        .model
        .columns
        .get(column)
        .is_some_and(|c| matches!((c.min, c.max), (Some(lo), Some(hi)) if lo == hi))
}

/// Draw one fresh value for a primary-key column, from the parent pool when
/// the column is also a foreign key (values must stay inside the referenced
/// domain) and from its own marginal otherwise.
fn sample_uniqueness_value(
    column: &str,
    guard: &PkGuard,
    rel_pools: &mut [RelPool],
    rng: &mut rand::rngs::StdRng,
) -> Value {
    if let Some(rel) = rel_pools.iter_mut().find(|r| r.column == column) {
        return rel
            .pool
            .sample_one(rel.strategy, rng)
            .unwrap_or(Value::Null);
    }
    // A PII key must be redrawn through its provider: the stored marginal is a
    // placeholder and would emit `__pii_level_N` strings.
    if let Some(provider) = guard
        .model
        .columns
        .get(column)
        .and_then(|column| column.pii)
    {
        let style = guard
            .model
            .columns
            .get(column)
            .and_then(|c| c.pii_phone_style)
            .unwrap_or(crate::synth::pii::PhoneStyle::UsDefault);
        return Value::String(crate::synth::pii::generate_value_with_style(
            provider, style, rng,
        ));
    }
    gen_column_value(
        guard.model.columns.get(column),
        rng.gen::<f64>(),
        guard.config.enforce_min_max_values,
    )
}

/// True when `column` is an individually unique key of `model`: the single
/// primary-key column or a column covered by a single-column unique index
/// recorded at train time (issue #136). Members of a composite key are not
/// individually unique, and ordinary referenced columns are not keys at
/// all — neither must be forced unique per row.
fn is_unique_key_column(model: &TableModel, column: &str) -> bool {
    (model.pk.len() == 1 && model.pk[0] == column)
        || model.unique_columns.iter().any(|c| c == column)
}

/// The on-grid points a clipped, quantized marginal draw can land on inside
/// the trained `[min, max]`. `capacity` counts them; [`Self::next_unseen`]
/// hands them out in order so uniqueness can be filled deterministically
/// instead of spinning redraws (issue #136).
struct BoundedDomain {
    capacity: usize,
    cursor: usize,
    kind: DomainKind,
}

enum DomainKind {
    /// Integer grid: `lo + index`.
    Int { lo: f64 },
    /// Decimal grid: `quantize(lo + index * step, scale)`.
    Decimal { lo: f64, step: f64, scale: u8 },
    /// Datetime grid: `lo` is aligned down to the format's step so every
    /// renderable value in range is reachable; `format: None` emits the raw
    /// epoch like `gen_column_value` does for unformatted datetimes.
    Datetime {
        lo: f64,
        step: f64,
        format: Option<String>,
    },
}

impl BoundedDomain {
    fn value_at(&self, index: usize) -> Option<Value> {
        match &self.kind {
            DomainKind::Int { lo } => Some(Value::from((lo + index as f64) as i64)),
            DomainKind::Decimal { lo, step, scale } => {
                Some(Value::from(quantize(lo + index as f64 * step, *scale)))
            }
            DomainKind::Datetime { lo, step, format } => {
                let epoch = lo + index as f64 * step;
                match format {
                    Some(fmt) => {
                        crate::synth::datetime::format_epoch(epoch, fmt).map(Value::String)
                    }
                    None => Some(Value::from(epoch)),
                }
            }
        }
    }

    /// Next domain value not already in `seen`, advancing the cursor past
    /// every candidate tried. `None` once the domain is exhausted.
    fn next_unseen(&mut self, seen: &mut std::collections::HashSet<String>) -> Option<Value> {
        while self.cursor < self.capacity {
            let index = self.cursor;
            self.cursor += 1;
            if let Some(value) = self.value_at(index) {
                if seen.insert(value.to_string()) {
                    return Some(value);
                }
            }
        }
        None
    }
}

/// Bounded unique-value domain of a marginal column, or `None` when the
/// marginal can produce effectively unlimited distinct values: continuous
/// numeric without `decimal_scale`, missing min/max, categorical levels
/// (enumerated separately), or `enforce_min_max_values` turned off (the
/// draw is then unclipped and the trained range no longer bounds it).
fn bounded_domain(
    model: &TableModel,
    column: &str,
    enforce_min_max: bool,
) -> Option<BoundedDomain> {
    if !enforce_min_max {
        return None;
    }
    let col = model.columns.get(column)?;
    if matches!(
        col.marginal,
        crate::synth::marginal::Marginal::Categorical(_)
    ) {
        return None;
    }
    let (min, max) = (col.min?, col.max?);
    if !min.is_finite() || !max.is_finite() || max < min {
        return None;
    }
    let capacity = |count: f64| -> Option<usize> {
        if !count.is_finite() || count < 1.0 || count > usize::MAX as f64 {
            return None;
        }
        Some(count as usize)
    };
    match col.logical_type {
        crate::synth::model::LogicalType::Numerical => match col.rounding {
            Some(0) => {
                let (lo, hi) = grid_bounds(min, max, 0);
                Some(BoundedDomain {
                    capacity: capacity(hi - lo + 1.0)?,
                    cursor: 0,
                    kind: DomainKind::Int { lo },
                })
            }
            _ => {
                let scale = col.decimal_scale?;
                let step = 10f64.powi(-(scale as i32));
                let (lo, hi) = grid_bounds(min, max, scale);
                if lo
                    .partial_cmp(&hi)
                    .is_none_or(|ord| ord == std::cmp::Ordering::Greater)
                {
                    return None;
                }
                Some(BoundedDomain {
                    capacity: capacity(((hi - lo) / step).round() + 1.0)?,
                    cursor: 0,
                    kind: DomainKind::Decimal { lo, step, scale },
                })
            }
        },
        crate::synth::model::LogicalType::Datetime => {
            let step = col
                .datetime_format
                .as_deref()
                .map(datetime_step_seconds)
                .unwrap_or(1.0);
            if step <= 0.0 {
                return None;
            }
            // Align `lo` down to the step lattice (e.g. midnight for a
            // date-only format) so the lattice covers every renderable
            // value in [min, max], not just one phase of it.
            let lo = min - min.rem_euclid(step);
            Some(BoundedDomain {
                capacity: capacity(((max - lo) / step).floor() + 1.0)?,
                cursor: 0,
                kind: DomainKind::Datetime {
                    lo,
                    step,
                    format: col.datetime_format.clone(),
                },
            })
        }
        crate::synth::model::LogicalType::Categorical => None,
    }
}

/// Deterministic source of still-unused values for the uniqueness fill:
/// either the enumerable domain (categorical levels, FK pool distinct
/// values, bounded min/max grid) or nothing for effectively unbounded
/// sources (continuous marginals, PII providers).
enum UniqueFill {
    List { values: Vec<Value>, cursor: usize },
    Grid(BoundedDomain),
}

impl UniqueFill {
    fn next_unseen(&mut self, seen: &mut std::collections::HashSet<String>) -> Option<Value> {
        match self {
            UniqueFill::List { values, cursor } => {
                while *cursor < values.len() {
                    let value = values[*cursor].clone();
                    *cursor += 1;
                    if seen.insert(value.to_string()) {
                        return Some(value);
                    }
                }
                None
            }
            UniqueFill::Grid(domain) => domain.next_unseen(seen),
        }
    }
}

/// Domain enumeration for one referenced key column, mirroring the order
/// `gen_column_value`/the FK pool would produce values.
fn uniqueness_fill(
    column_model: Option<&crate::synth::model::ColumnModel>,
    fk_pool_values: Option<Vec<Value>>,
    model: &TableModel,
    column: &str,
    enforce_min_max: bool,
) -> Option<UniqueFill> {
    if let Some(values) = fk_pool_values {
        return Some(UniqueFill::List { values, cursor: 0 });
    }
    let column_model = column_model?;
    if column_model.pii.is_some() {
        return None;
    }
    if let crate::synth::marginal::Marginal::Categorical(p) = &column_model.marginal {
        let numerical = matches!(
            column_model.logical_type,
            crate::synth::model::LogicalType::Numerical
        );
        let values = p
            .values
            .iter()
            .map(|value| {
                if numerical {
                    numeric_value_or_string(value.clone())
                } else {
                    Value::String(value.clone())
                }
            })
            .collect();
        return Some(UniqueFill::List { values, cursor: 0 });
    }
    bounded_domain(model, column, enforce_min_max).map(UniqueFill::Grid)
}

/// Number of distinct values the learned marginal can produce, when that is
/// knowable (`None` = unbounded, e.g. a continuous marginal or a datetime
/// epoch axis). Only the redraw-vs-extrapolate decision reads it.
fn pk_value_space(model: &TableModel, column: &str) -> Option<usize> {
    let col = model.columns.get(column)?;
    if let crate::synth::marginal::Marginal::Categorical(p) = &col.marginal {
        return Some(p.values.len());
    }
    let (min, max) = (col.min?, col.max?);
    if !min.is_finite() || !max.is_finite() || max < min {
        return None;
    }
    // A datetime key's space is its formatted step, not its epoch span: a
    // date-only key has one value per day, so redraw would spin for nothing.
    let step = match col.logical_type {
        crate::synth::model::LogicalType::Datetime => col
            .datetime_format
            .as_deref()
            .map(datetime_step_seconds)
            .unwrap_or(1.0),
        _ => match col.rounding {
            Some(0) => 1.0,
            _ => 10f64.powi(-(col.decimal_scale? as i32)),
        },
    };
    if step <= 0.0 {
        return None;
    }
    let span = (max - min) / step;
    if !span.is_finite() || span < 0.0 || span > usize::MAX as f64 {
        return None;
    }
    Some(span.round() as usize + 1)
}

/// Redraw the slot from the marginal until it holds an unseen value. Returns
/// `false` when the budget runs out (the caller then extrapolates).
fn redraw_unique(
    slot: &mut Value,
    column: &str,
    guard: &PkGuard,
    rel_pools: &mut [RelPool],
    rng: &mut rand::rngs::StdRng,
    seen: &mut std::collections::HashSet<String>,
) -> bool {
    for _ in 0..10_000 {
        let candidate = sample_uniqueness_value(column, guard, rel_pools, rng);
        if candidate.is_null() {
            continue;
        }
        if seen.insert(candidate.to_string()) {
            *slot = candidate;
            return true;
        }
    }
    false
}

/// Extend a numeric or datetime primary key past its trained maximum with a
/// deterministic sequence (`max + step`, `max + 2*step`, ...). Categorical
/// (string) values have no safe extension, so they return `None` and the
/// caller reports the impossibility.
fn extrapolate_unique(
    column: &str,
    guard: &PkGuard,
    extra: &mut usize,
    seen: &mut std::collections::HashSet<String>,
) -> Option<Value> {
    loop {
        *extra += 1;
        if *extra > 10_000_000 {
            return None;
        }
        let candidate = extrapolated_value(guard.model, column, *extra)?;
        if seen.insert(candidate.to_string()) {
            return Some(candidate);
        }
    }
}

/// The `extra`-th value past the trained domain for a numeric or datetime
/// column (`None` for a categorical one, which has no safe extension).
fn extrapolated_value(model: &TableModel, column: &str, extra: usize) -> Option<Value> {
    let col = model.columns.get(column)?;
    match col.logical_type {
        crate::synth::model::LogicalType::Numerical => {
            let base = col.max?;
            let step = match col.rounding {
                Some(0) => 1.0,
                _ => col
                    .decimal_scale
                    .map(|scale| 10f64.powi(-(scale as i32)))
                    .unwrap_or(1.0),
            };
            let value = base + step * (extra as f64);
            if col.rounding == Some(0) {
                Some(Value::from(value as i64))
            } else {
                Some(Value::from(quantize(value, col.decimal_scale.unwrap_or(0))))
            }
        }
        crate::synth::model::LogicalType::Datetime => {
            let base = col.max?;
            let format = col.datetime_format.as_deref();
            // A date-only format ignores sub-day advances, so stepping by one
            // second would spend the whole budget on the same string.
            let step = format.map(datetime_step_seconds).unwrap_or(1.0);
            let value = base + step * (extra as f64);
            match format {
                Some(fmt) => Some(Value::String(crate::synth::datetime::format_epoch(
                    value, fmt,
                )?)),
                None => Some(Value::from(value)),
            }
        }
        crate::synth::model::LogicalType::Categorical => None,
    }
}

/// Step that actually changes a rendered datetime: one day for a date-only
/// format, one second otherwise.
fn datetime_step_seconds(format: &str) -> f64 {
    const TIME_DIRECTIVES: [&str; 9] = ["%H", "%M", "%S", "%T", "%R", "%I", "%p", "%f", "%.f"];
    if TIME_DIRECTIVES
        .iter()
        .any(|directive| format.contains(directive))
    {
        1.0
    } else {
        86_400.0
    }
}

/// Enforce `model.pk` uniqueness on the copula-generated values (issue #82).
///
/// A single-column primary key is rejection-redrawn like a referenced key, and
/// when the observed value space is too small for the requested row count the
/// surplus is extrapolated past the trained domain (integer ids continue the
/// sequence, dates advance by seconds) so the export stays loadable rather
/// than repeating keys. A composite primary key is redrawn by tuple. NULLs are
/// not counted: a primary key is `NOT NULL` in any real schema, and excluding
/// them keeps nullable-column fixtures unchanged.
fn enforce_primary_key_uniqueness(
    rows: &mut [Vec<Value>],
    guard: &PkGuard,
    rel_pools: &mut [RelPool],
    rng: &mut rand::rngs::StdRng,
) -> Result<(), String> {
    let PkGuard {
        table_name,
        model,
        column_order,
        ..
    } = *guard;
    let row_count = rows.len();
    if row_count <= 1 || model.pk.is_empty() {
        return Ok(());
    }

    // A pk column absent from `column_order` cannot be checked; the model's
    // copula column set is the source of truth for what was generated.
    let pk_indices: Vec<usize> = model
        .pk
        .iter()
        .filter_map(|name| column_order.iter().position(|c| c == name))
        .collect();
    if pk_indices.is_empty() {
        return Ok(());
    }
    let pk_names: Vec<&str> = pk_indices
        .iter()
        .map(|&index| column_order[index].as_str())
        .collect();

    if pk_indices.len() == 1 {
        let index = pk_indices[0];
        let column = pk_names[0];
        if pk_column_is_frozen(guard, column) {
            return Ok(());
        }

        // When the observed value space already fits the requested rows, redraw
        // can fill every slot from the learned marginal. Otherwise (scale-up
        // past the trained keys) the surplus is extrapolated past the domain.
        // A PII key draws from its provider, whose domain is unbounded.
        let is_pii = model
            .columns
            .get(column)
            .is_some_and(|column| column.pii.is_some());
        let feasible = is_pii
            || pk_value_space(model, column)
                .map(|space| space >= row_count)
                .unwrap_or(true);

        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut extra = 0usize;
        for row in rows.iter_mut() {
            if row[index].is_null() {
                continue;
            }
            if seen.insert(row[index].to_string()) {
                continue;
            }
            if feasible && redraw_unique(&mut row[index], column, guard, rel_pools, rng, &mut seen)
            {
                continue;
            }
            let candidate =
                extrapolate_unique(column, guard, &mut extra, &mut seen).ok_or_else(|| {
                    format!(
                        "primary key column '{}.{}' cannot supply {row_count} unique values: \
                         its observed space is exhausted and the marginal is not numeric or \
                         datetime, so it cannot be extended; reduce --rows or drop the table \
                         from the rules",
                        table_name, column
                    )
                })?;
            row[index] = candidate;
        }
        return Ok(());
    }

    // Composite primary key: members may repeat individually, only the tuple
    // must be unique.
    let frozen: Vec<bool> = pk_names
        .iter()
        .map(|name| pk_column_is_frozen(guard, name))
        .collect();
    if frozen.iter().all(|is_frozen| *is_frozen) {
        return Ok(());
    }

    fn tuple_key(row: &[Value], pk_indices: &[usize]) -> Option<String> {
        if pk_indices.iter().any(|&index| row[index].is_null()) {
            return None;
        }
        Some(
            pk_indices
                .iter()
                .map(|&index| row[index].to_string())
                .collect::<Vec<String>>()
                .join("\u{1f}"),
        )
    }

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in rows.iter_mut() {
        let Some(key) = tuple_key(row, &pk_indices) else {
            continue;
        };
        if seen.insert(key) {
            continue;
        }
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            if attempts >= 10_000 {
                return Err(format!(
                    "composite primary key ({}) on table '{}' exhausted its value space \
                     after {attempts} redraws but {row_count} rows are requested; duplicated \
                     primary keys cannot be inserted back into the source table",
                    pk_names.join(", "),
                    table_name
                ));
            }
            for (slot, &index) in pk_indices.iter().enumerate() {
                if frozen[slot] {
                    continue;
                }
                let column = column_order[index].as_str();
                // Redraw first: it keeps the trained marginals while they can
                // still cover the rows. Once the tuple space is exhausted,
                // extend numeric/date members instead of failing.
                let candidate = if attempts <= 100 {
                    sample_uniqueness_value(column, guard, rel_pools, rng)
                } else {
                    extrapolated_value(model, column, attempts)
                        .unwrap_or_else(|| sample_uniqueness_value(column, guard, rel_pools, rng))
                };
                if !candidate.is_null() {
                    row[index] = candidate;
                }
            }
            if let Some(key) = tuple_key(row, &pk_indices) {
                if seen.insert(key) {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn round_to_scale(value: f64, scale: u8, strategy: rust_decimal::RoundingStrategy) -> f64 {
    use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
    use rust_decimal::Decimal;

    let Some(dec) = Decimal::from_f64(value) else {
        return value;
    };
    let dp = u32::from(scale).min(Decimal::MAX_SCALE);
    let rounded = dec.round_dp_with_strategy(dp, strategy);
    rounded.to_f64().unwrap_or(value)
}

/// Quantize to `scale` decimals, half away from zero.
fn quantize(value: f64, scale: u8) -> f64 {
    round_to_scale(
        value,
        scale,
        rust_decimal::RoundingStrategy::MidpointAwayFromZero,
    )
}

/// The tightest on-grid interval covering `[min, max]`: smallest grid point
/// `>= min` and largest grid point `<= max`. Clamping a quantized value to
/// these keeps it both on the output grid and inside the trained range —
/// clamping to raw `min`/`max` after quantization would let half-up rounding
/// push a value past the range (e.g. max 1.225 at scale 2 rounding up to 1.23).
fn grid_bounds(min: f64, max: f64, scale: u8) -> (f64, f64) {
    (
        round_to_scale(
            min,
            scale,
            rust_decimal::RoundingStrategy::ToPositiveInfinity,
        ),
        round_to_scale(
            max,
            scale,
            rust_decimal::RoundingStrategy::ToNegativeInfinity,
        ),
    )
}

fn gen_column_value(
    column_model: Option<&crate::synth::model::ColumnModel>,
    uniform_val: f64,
    enforce_min_max_values: bool,
) -> Value {
    // Clip uniform to (ε, 1-ε) to avoid ppf at extremes
    const EPS: f64 = 1e-12;
    let uniform_val = uniform_val.clamp(EPS, 1.0 - EPS);

    // A column whose training sample held only NULLs is kept in the model so
    // the generated table keeps the column, but there is nothing to sample:
    // emit NULL rather than a constant fabricated by a degenerate marginal.
    if let Some(column_model) = column_model {
        if column_model.null_rate.is_some_and(|rate| rate >= 1.0) {
            return Value::Null;
        }
    }

    match column_model.map(|c| &c.marginal) {
        Some(crate::synth::marginal::Marginal::Categorical(p)) => {
            let idx = p.sample_index(uniform_val);
            let value = p.values.get(idx).cloned().unwrap_or_default();
            if column_model
                .map(|column| {
                    matches!(
                        column.logical_type,
                        crate::synth::model::LogicalType::Numerical
                    )
                })
                .unwrap_or(false)
            {
                numeric_value_or_string(value)
            } else {
                Value::String(value)
            }
        }
        Some(marginal) => {
            let mut generated = marginal.inverse_cdf(uniform_val);
            // Clip to min/max if enabled
            if enforce_min_max_values {
                if let Some(col_model) = column_model {
                    if let Some(min) = col_model.min {
                        generated = generated.max(min);
                    }
                    if let Some(max) = col_model.max {
                        generated = generated.min(max);
                    }
                }
            }
            if let Some(col) = column_model {
                if matches!(col.logical_type, crate::synth::model::LogicalType::Datetime) {
                    if let Some(fmt) = col.datetime_format.as_deref() {
                        return crate::synth::datetime::format_epoch(generated, fmt)
                            .map(Value::String)
                            .unwrap_or(Value::Null);
                    }
                }
            }
            let is_integer_column = column_model.and_then(|c| c.rounding) == Some(0);
            let decimal_scale = column_model
                .filter(|c| matches!(c.logical_type, crate::synth::model::LogicalType::Numerical))
                .and_then(|c| c.decimal_scale);
            if !is_integer_column && decimal_scale.is_none() {
                return Value::from(generated);
            }

            let scale = if is_integer_column {
                0
            } else {
                decimal_scale.unwrap_or(0)
            };
            let mut snapped = if is_integer_column {
                generated.round()
            } else {
                quantize(generated, scale)
            };
            if enforce_min_max_values {
                if let Some((min, max)) = column_model.and_then(|c| Some((c.min?, c.max?))) {
                    let (lo, hi) = grid_bounds(min, max, scale);
                    // Degenerate ranges (no grid point inside [min, max]) keep
                    // the pre-quantization clip result.
                    if lo <= hi {
                        snapped = snapped.clamp(lo, hi);
                    }
                }
            }
            if is_integer_column {
                Value::from(snapped as i64)
            } else {
                Value::from(snapped)
            }
        }
        None => Value::Null,
    }
}

fn numeric_value_or_string(value: String) -> Value {
    // Only coerce when the number round-trips back to the exact original
    // spelling. Code-like strings ("0510", "1.50", "1e5") parse numerically but
    // carry significant formatting (leading zeros, trailing zeros, exponents);
    // emitting them as numbers would silently change the data (issue #114).
    if let Ok(integer) = value.parse::<i64>() {
        if integer.to_string() == value {
            return Value::from(integer);
        }
        return Value::String(value);
    }
    match value.parse::<f64>() {
        Ok(float) if float.to_string() == value => serde_json::Number::from_f64(float)
            .map(Value::Number)
            .unwrap_or(Value::String(value)),
        _ => Value::String(value),
    }
}

fn effective_null_rate(
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    table_name: &str,
    col_name: &str,
    is_referenced: bool,
) -> f64 {
    // Phase 4 (plan §1) overwrites every row, so a trained NULL rate on a
    // fixed/values/fixed_range column must not inject NULLs first.
    if let Some(column_rule) = rule
        .columns
        .get(col_name)
        .filter(|column_rule| column_rule.has_column_override())
    {
        // `validate` (V2) already rejects this, so the warning only fires for
        // callers that generate without validating. Stage 4 overwrites every
        // row, so both rates are ignored either way.
        let rule_rate = column_rule.null_rate.unwrap_or(0.0);
        let model_rate = model
            .columns
            .get(col_name)
            .and_then(|c| c.null_rate)
            .unwrap_or(0.0);
        if model_rate > 0.0 {
            eprintln!(
                "warning: column '{}.{}' has a fixed/values/fixed_range rule; ignoring trained null_rate {}",
                table_name, col_name, model_rate
            );
        }
        if rule_rate > 0.0 {
            eprintln!(
                "warning: column '{}.{}' has a fixed/values/fixed_range rule; ignoring rule null_rate {}",
                table_name, col_name, rule_rate
            );
        }
        return 0.0;
    }

    let rate = rule
        .columns
        .get(col_name)
        .and_then(|c| c.null_rate)
        .or_else(|| model.columns.get(col_name).and_then(|c| c.null_rate))
        .unwrap_or(0.0);
    if is_referenced && rate > 0.0 {
        eprintln!(
            "warning: referenced column '{}.{}' cannot be NULL; ignoring null_rate {}",
            table_name, col_name, rate
        );
        0.0
    } else {
        rate
    }
}

fn column_null_rng(base: Option<u64>, table: &str, column: &str) -> rand::rngs::StdRng {
    match table_seed(base, &format!("{}:{}:null", table, column)) {
        Some(s) => rand::rngs::StdRng::seed_from_u64(s),
        None => rand::rngs::StdRng::from_entropy(),
    }
}

/// Stable seed for a PII column, used by `stable_mapping` to derive one fake
/// value per placeholder level.
fn column_pii_seed(base: Option<u64>, table: &str, column: &str) -> u64 {
    table_seed(base, &format!("{}:{}:pii", table, column)).unwrap_or(0)
}

/// In-place Fisher-Yates, used to keep modeled FK assignments from forming
/// contiguous parent blocks.
fn shuffle_in_place(values: &mut [Value], rng: &mut impl Rng) {
    for index in (1..values.len()).rev() {
        let other = rng.gen_range(0..=index);
        values.swap(index, other);
    }
}

// 同一 --seed 下各表不能共用一条高斯流：djb2（跨平台/版本稳定）混淆出每表种子
fn table_seed(base: Option<u64>, table: &str) -> Option<u64> {
    base.map(|s| {
        let mut h = 5381u64;
        for b in table.as_bytes() {
            h = h.wrapping_mul(33).wrapping_add(u64::from(*b));
        }
        s ^ h
    })
}

/// Independent per-column stream for phase-4 rules, seeded djb2-style so the
/// same `--seed` reproduces the same draw and other columns are untouched.
fn column_value_rng(
    base: Option<u64>,
    table: &str,
    column: &str,
    purpose: &str,
) -> rand::rngs::StdRng {
    match table_seed(base, &format!("{}:{}:{}", table, column, purpose)) {
        Some(s) => rand::rngs::StdRng::seed_from_u64(s),
        None => rand::rngs::StdRng::from_entropy(),
    }
}

/// Compare each `values` pool's declared weights with the shares actually
/// generated (#76-C). Purely observational: the caller only warns.
fn check_value_pools(
    rows: &[Vec<Value>],
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    column_order: &[String],
) -> Vec<ValuePoolOutcome> {
    let mut outcomes = Vec::new();
    if rows.is_empty() {
        return outcomes;
    }

    for (col_idx, col_name) in column_order.iter().enumerate() {
        let Some(pool) = rule
            .columns
            .get(col_name)
            .and_then(|column_rule| column_rule.values.as_ref())
        else {
            continue;
        };

        let column_model = model.columns.get(col_name);
        let declared_raw: Vec<(String, f64)> = match pool {
            ValuePool::Weighted(weights) => weights
                .iter()
                .map(|(value, w)| (value.clone(), *w))
                .collect(),
            ValuePool::Uniform(values) => {
                let share = 1.0 / values.len() as f64;
                values.iter().map(|value| (value.clone(), share)).collect()
            }
        };
        let total: f64 = declared_raw.iter().map(|(_, weight)| weight).sum();
        if total <= 0.0 {
            continue;
        }

        let row_count = rows.len() as f64;
        let mut declared = Vec::with_capacity(declared_raw.len());
        let mut actual = Vec::with_capacity(declared_raw.len());
        let mut max_deviation = 0.0f64;
        for (value, weight) in &declared_raw {
            let share = weight / total;
            let typed = typed_literal(value, column_model);
            let hits = rows
                .iter()
                .filter(|row| row.get(col_idx) == Some(&typed))
                .count() as f64;
            let observed = hits / row_count;
            max_deviation = max_deviation.max((observed - share).abs());
            declared.push((value.clone(), share));
            actual.push((value.clone(), observed));
        }

        outcomes.push(ValuePoolOutcome {
            table: table_name.to_string(),
            column: col_name.clone(),
            declared,
            actual,
            max_deviation,
        });
    }

    outcomes
}

/// A round's rewrites, kept so a round that moves no predicate can be undone:
/// the branch position, its flip count before the round, and the pre-write
/// snapshot of every row it touched.
type RepairBackup = (usize, usize, Vec<(usize, Vec<Value>)>);

/// Measure every `branches[]` predicate and rewrite rows until each target is
/// met, in at most `rules::MAX_REPAIR_ROUNDS` rounds (issue #70).
///
/// Only `repair.set` literals are written; a branch whose predicate does not
/// depend on those columns cannot make progress and is reported as `Fail`
/// instead of looping or silently passing.
fn apply_branch_repair(
    rows: &mut [Vec<Value>],
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    column_order: &[String],
    referenced_targets: &std::collections::HashSet<String>,
    parent_snapshots: &[ParentTableSnapshot<'_>],
) -> Result<Vec<BranchOutcome>, String> {
    if rule.branches.is_empty() {
        return Ok(Vec::new());
    }

    let index_of: HashMap<&str, usize> = column_order
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();

    let mut prepared = Vec::with_capacity(rule.branches.len());
    for branch in &rule.branches {
        let predicate = crate::synth::expr::Expr::parse(&branch.predicate).map_err(|e| {
            format!(
                "table '{}' branch '{}': predicate '{}' rejected: {}",
                table_name, branch.id, branch.predicate, e
            )
        })?;
        for name in predicate.referenced_columns() {
            if !index_of.contains_key(name.as_str()) {
                return Err(format!(
                    "table '{}' branch '{}': predicate references unknown column '{}'",
                    table_name, branch.id, name
                ));
            }
        }

        let derived: std::collections::HashSet<&str> = rule
            .derive
            .iter()
            .map(|entry| entry.column.as_str())
            .collect();
        let mut assignments = Vec::with_capacity(branch.repair.set.len());
        for (column, literal) in &branch.repair.set {
            let Some(&index) = index_of.get(column.as_str()) else {
                return Err(format!(
                    "table '{}' branch '{}': repair.set targets unknown column '{}'",
                    table_name, branch.id, column
                ));
            };
            if rule.relationships.iter().any(|rel| &rel.pk == column) {
                return Err(format!(
                    "table '{}' branch '{}': repair.set cannot write FK column '{}' (referential integrity)",
                    table_name, branch.id, column
                ));
            }
            if referenced_targets.contains(&format!("{}.{}", table_name, column)) {
                return Err(format!(
                    "table '{}' branch '{}': repair.set cannot write parent key '{}.{}' referenced by another table (uniqueness is enforced before the repair phase)",
                    table_name, branch.id, table_name, column
                ));
            }
            if derived.contains(column.as_str()) {
                return Err(format!(
                    "table '{}' branch '{}': repair.set cannot write derived column '{}'",
                    table_name, branch.id, column
                ));
            }
            if rule
                .columns
                .get(column)
                .is_some_and(|column_rule| column_rule.has_column_override())
            {
                return Err(format!(
                    "table '{}' branch '{}': repair.set cannot write pinned column '{}'",
                    table_name, branch.id, column
                ));
            }
            assignments.push((
                index,
                typed_literal(literal, model.columns.get(column.as_str())),
            ));
        }

        prepared.push((branch, predicate, assignments));
    }

    // The candidate filter below has to know what a `set` does to *derived*
    // columns: `repair.set` cannot write a derive target, but it can write a
    // derive source, and `derive` only runs at the end of the round. Judging a
    // simulated row without re-deriving it both misses destruction that only
    // shows up after `derive` and lets a sibling overwrite cells a branch just
    // wrote for a derived predicate.
    let derive_plan = DerivePlan::build(table_name, rule, model, column_order, parent_snapshots)?;

    // A predicate that cannot be evaluated on a single row is a type or
    // column mistake (e.g. `bs == \'1\'` against a numeric column), not an
    // uncovered branch. Fail loudly instead of reporting 0% coverage.
    for (branch, predicate, _) in &prepared {
        if rows.is_empty() {
            break;
        }
        let (matching, failures) = measure_predicate(rows, predicate, &index_of);
        if failures == rows.len() {
            let sample = rows.first().map(|row| {
                predicate.eval_bool(&|name: &str| {
                    index_of
                        .get(name)
                        .and_then(|index| row.get(*index))
                        .cloned()
                })
            });
            let detail = match sample {
                Some(Err(error)) => error.to_string(),
                _ => "unknown evaluation error".to_string(),
            };
            return Err(format!(
                "table '{}' branch '{}': predicate '{}' could not be evaluated on any of the {} generated row(s): {}",
                table_name,
                branch.id,
                branch.predicate,
                rows.len(),
                detail
            ));
        }
        let _ = matching;
    }

    let mut outcomes: Vec<BranchOutcome> = prepared
        .iter()
        .map(|(branch, _, _)| BranchOutcome {
            id: branch.id.clone(),
            target_ratio: branch.target_ratio,
            actual_ratio: 0.0,
            status: CoverageStatus::Warn,
            rounds: 0,
            flips: 0,
            failed_evaluations: 0,
        })
        .collect();

    let mut rounds_used = 0usize;
    for _round in 0..crate::synth::rules::MAX_REPAIR_ROUNDS {
        let mut touched = 0usize;
        // Branches measured at or under their target still need their matches:
        // `set` can only add matches, so a branch that has not reached its
        // target cannot claw back a row another branch converts away. A branch
        // that is *over* target is the opposite case — converting its surplus
        // is how a partition reaches its targets — so its matches stay
        // available (see `destroys_protected_coverage` below, which is what
        // actually protects the rows; being under target alone is not enough
        // when the sibling writes a column this predicate does not read).
        let protected: Vec<bool> = prepared
            .iter()
            .map(|(branch, predicate, _)| {
                let (matching, _) = measure_predicate(rows, predicate, &index_of);
                let actual = matching as f64 / rows.len().max(1) as f64;
                let tolerance = branch
                    .tolerance
                    .unwrap_or(crate::synth::rules::DEFAULT_BRANCH_TOLERANCE);
                actual <= branch.target_ratio + tolerance
            })
            .collect();
        // A rewrite is destructive only when it turns a row that matches a
        // protected sibling into one that no longer does. Writing a column the
        // sibling's predicate does not read destroys nothing, so two branches
        // on disjoint columns may stack on the same rows in the same round.
        let destroys_protected_coverage =
            |position: usize, row: &[Value], assignments: &[(usize, Value)]| {
                prepared.iter().enumerate().any(|(other, (_, sibling, _))| {
                    if other == position || !protected[other] {
                        return false;
                    }
                    // Both sides are judged after re-running `derive`: within a
                    // round the derived columns of rows a sibling just rewrote
                    // are stale, and a write to a derive source does not change
                    // them until the round-end pass. Simulating the write
                    // without the derive both overlooks destruction and lets a
                    // sibling clobber rows a branch just wrote.
                    let mut before = row.to_vec();
                    if derive_plan.apply_to_row(&mut before).is_err() {
                        // A row this branch cannot derive would abort the
                        // round-end pass as well; let that pass report it
                        // rather than turning a configuration error into a
                        // silently skipped candidate.
                        return false;
                    }
                    if !predicate_matches(sibling, &before, &index_of) {
                        return false;
                    }
                    let mut after = row.to_vec();
                    for (index, value) in assignments {
                        after[*index] = value.clone();
                    }
                    if derive_plan.apply_to_row(&mut after).is_err() {
                        return false;
                    }
                    !predicate_matches(sibling, &after, &index_of)
                })
            };
        // `(branch position, flips before the round, [(row index, snapshot)])`.
        let mut backups: Vec<RepairBackup> = Vec::new();

        for (position, (branch, predicate, assignments)) in prepared.iter().enumerate() {
            let (matching, failures) = measure_predicate(rows, predicate, &index_of);
            let row_count = rows.len().max(1);
            let actual = matching as f64 / row_count as f64;
            let tolerance = branch
                .tolerance
                .unwrap_or(crate::synth::rules::DEFAULT_BRANCH_TOLERANCE);

            outcomes[position].actual_ratio = actual;
            outcomes[position].failed_evaluations = failures;

            if (actual - branch.target_ratio).abs() <= tolerance {
                continue;
            }

            let wanted = (branch.target_ratio * row_count as f64).round() as usize;
            if wanted <= matching {
                // `set` can only make new rows match; overshoot is reported,
                // never silently "fixed" by writing values we cannot derive.
                continue;
            }

            let candidates: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !predicate_matches(predicate, row, &index_of))
                .filter(|(_, row)| !destroys_protected_coverage(position, row, assignments))
                .map(|(index, _)| index)
                .collect();
            let needed = (wanted - matching).min(candidates.len());
            if needed == 0 {
                continue;
            }

            // Spread the rewrites over the candidate list instead of
            // clustering them on the first rows. Snapshot every row we touch so
            // a round that turns out to move nothing can be undone instead of
            // leaving `set` values behind.
            let flips_before = outcomes[position].flips;
            let mut backup: Vec<(usize, Vec<Value>)> = Vec::with_capacity(needed);
            for pick in 0..needed {
                let offset = pick * candidates.len() / needed;
                let candidate = candidates[offset.min(candidates.len() - 1)];
                backup.push((candidate, rows[candidate].clone()));
                for (index, value) in assignments {
                    rows[candidate][*index] = value.clone();
                }
                outcomes[position].flips += 1;
                touched += 1;
            }
            backups.push((position, flips_before, backup));
        }

        if touched == 0 {
            break;
        }
        rounds_used += 1;

        // `derive` is idempotent and may read a column the repair just wrote,
        // so it must run *before* progress is measured: a predicate that reads
        // a derived column cannot be judged until its inputs are refreshed.
        apply_derive_rules(
            rows,
            table_name,
            rule,
            model,
            column_order,
            referenced_targets,
            parent_snapshots,
        )?;

        // A repair that cannot move any predicate (typically `set` writing
        // columns the predicate does not read) must stop instead of burning
        // the remaining rounds, and must leave no trace behind.
        let progressed = prepared
            .iter()
            .enumerate()
            .any(|(position, (_, predicate, _))| {
                let (matching, _) = measure_predicate(rows, predicate, &index_of);
                let actual = matching as f64 / rows.len().max(1) as f64;
                (actual - outcomes[position].actual_ratio).abs() > f64::EPSILON
            });
        if !progressed {
            for (position, flips_before, backup) in backups.drain(..) {
                for (index, snapshot) in backup {
                    rows[index] = snapshot;
                }
                outcomes[position].flips = flips_before;
            }
            break;
        }
        backups.clear();
    }

    for (position, (branch, predicate, _)) in prepared.iter().enumerate() {
        let (matching, failures) = measure_predicate(rows, predicate, &index_of);
        let row_count = rows.len().max(1);
        let actual = matching as f64 / row_count as f64;
        let tolerance = branch
            .tolerance
            .unwrap_or(crate::synth::rules::DEFAULT_BRANCH_TOLERANCE);
        outcomes[position].actual_ratio = actual;
        outcomes[position].failed_evaluations = failures;
        outcomes[position].rounds = rounds_used;
        outcomes[position].status = if (actual - branch.target_ratio).abs() <= tolerance {
            CoverageStatus::Pass
        } else if outcomes[position].flips > 0 {
            CoverageStatus::Warn
        } else {
            CoverageStatus::Fail
        };
    }

    Ok(outcomes)
}

fn measure_predicate(
    rows: &[Vec<Value>],
    predicate: &crate::synth::expr::Expr,
    index_of: &HashMap<&str, usize>,
) -> (usize, usize) {
    let mut matching = 0usize;
    let mut failures = 0usize;
    for row in rows {
        match predicate.eval_bool(&|name: &str| {
            index_of
                .get(name)
                .and_then(|index| row.get(*index))
                .cloned()
        }) {
            Ok(true) => matching += 1,
            Ok(false) => {}
            Err(_) => failures += 1,
        }
    }
    (matching, failures)
}

fn predicate_matches(
    predicate: &crate::synth::expr::Expr,
    row: &[Value],
    index_of: &HashMap<&str, usize>,
) -> bool {
    predicate
        .eval_bool(&|name: &str| {
            index_of
                .get(name)
                .and_then(|index| row.get(*index))
                .cloned()
        })
        .unwrap_or(false)
}

/// Overwrite derived columns with `expr` evaluated over the finished row
/// (issue #70). Derive rules are applied in dependency order, so a rule may
/// reference a column another rule produced.
fn apply_derive_rules(
    rows: &mut [Vec<Value>],
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    column_order: &[String],
    referenced_targets: &std::collections::HashSet<String>,
    parent_snapshots: &[ParentTableSnapshot<'_>],
) -> Result<(), String> {
    let relationship_derives: usize = rule.relationships.iter().map(|rel| rel.derive.len()).sum();
    if rule.derive.is_empty() && relationship_derives == 0 {
        return Ok(());
    }

    for derive in rule
        .derive
        .iter()
        .chain(rule.relationships.iter().flat_map(|r| &r.derive))
    {
        if referenced_targets.contains(&format!("{}.{}", table_name, derive.column)) {
            return Err(format!(
                "table '{}': derive cannot target parent key '{}.{}' referenced by another table (uniqueness is enforced before the derive phase, so derived values could repeat)",
                table_name, table_name, derive.column
            ));
        }
    }

    DerivePlan::build(table_name, rule, model, column_order, parent_snapshots)?.apply_to_rows(rows)
}

/// Per-row `derive` evaluation in dependency order. The round-end pass applies
/// it to every row; the branch repair loop applies it to a *single* simulated
/// row, because `repair.set` may write a column a derived predicate reads.
struct DerivePlan {
    table_name: String,
    index_of: HashMap<String, usize>,
    steps: Vec<DeriveStep>,
    /// Issue #117: parent-side snapshot for `parent.<col>` lookups. `None`
    /// when the table has no relationship derive; the per-row lookup then
    /// answers every qualified name with SQL NULL (fail-soft, matching the
    /// unknown-column contract) but `build` has already rejected unknown
    /// names, so this only fires when the FK itself is NULL.
    cross: Option<ParentSnapshot>,
}

/// Snapshot of the referenced parent's derived-source columns, keyed by the
/// parent's key value (the value the child FK carries). Only the columns a
/// relationship derive actually reads are captured.
struct ParentSnapshot {
    /// FK column in the child (the relationship `pk`).
    fk_column: String,
    /// "parent.<col>" -> parent key value -> parent cell value.
    columns: HashMap<String, HashMap<Value, Value>>,
}

/// What the caller (`generate_with`) hands to `DerivePlan::build`: the
/// already-generated parent table plus its column order, borrowed.
struct ParentTableSnapshot<'a> {
    table: &'a str,
    rows: &'a [Vec<Value>],
    column_order: &'a [String],
}

struct DeriveStep {
    column: String,
    index: usize,
    expr: crate::synth::expr::Expr,
    is_integer: bool,
    scale: Option<u8>,
    /// Output shape decided at plan time (issue #94): a Bool expression fills
    /// the column with the trained text literals ("true"/"false"); anything
    /// else keeps the numeric path. Issue #117 adds a third shape: a
    /// statically-string expression (string functions) writes text directly.
    is_bool_output: bool,
    /// Issue #117: a string-function expression (static `Ty::String`) fills
    /// the target with the evaluated text via `eval_str` instead of the
    /// decimal path.
    is_string_output: bool,
}

/// A target column is a boolean target when its trained categorical
/// dictionary is exactly the true/false text pair (what a real BOOLEAN
/// column trains into, issue #102). JSON-bool samples never reach the model:
/// `profile` normalizes them to that same text pair.
fn is_bool_target(column_model: Option<&crate::synth::model::ColumnModel>) -> bool {
    let Some(column) = column_model else {
        return false;
    };
    match (&column.logical_type, &column.marginal) {
        (
            crate::synth::model::LogicalType::Categorical,
            crate::synth::marginal::Marginal::Categorical(params),
        ) => {
            let mut levels = params.values.iter().map(String::as_str).collect::<Vec<_>>();
            levels.sort_unstable();
            levels == ["false", "true"]
        }
        _ => false,
    }
}

impl DerivePlan {
    /// Parse and order the `derive` rules (Kahn over the derive graph: a target
    /// waits for the derive columns it references; cycles were already
    /// rejected by `rules.validate`).
    fn build(
        table_name: &str,
        rule: &crate::synth::rules::TableRule,
        model: &TableModel,
        column_order: &[String],
        parent_snapshots: &[ParentTableSnapshot<'_>],
    ) -> Result<Self, String> {
        let index_of: HashMap<&str, usize> = column_order
            .iter()
            .enumerate()
            .map(|(index, name)| (name.as_str(), index))
            .collect();

        let mut parsed: HashMap<&str, crate::synth::expr::Expr> = HashMap::new();
        for derive in &rule.derive {
            let expr = crate::synth::expr::Expr::parse(&derive.expr).map_err(|e| {
                format!(
                    "table '{}' derive '{}': expression '{}' rejected: {}",
                    table_name, derive.column, derive.expr, e
                )
            })?;
            parsed.insert(derive.column.as_str(), expr);
        }

        // Issue #117: relationship-level rules join the same plan; every
        // `parent.<col>` must exist in the referenced parent *model* and the
        // relationship must declare an FK column in this table.
        let mut cross_columns: HashMap<String, HashMap<Value, Value>> = HashMap::new();
        let mut cross_fk: Option<String> = None;
        for rel in &rule.relationships {
            if rel.derive.is_empty() {
                continue;
            }
            let Some((parent_table, parent_key)) =
                rel.references.first().and_then(|r| r.split_once('.'))
            else {
                return Err(format!(
                    "table '{}' relationship '{}': relationship derive needs a reference",
                    table_name, rel.pk
                ));
            };
            let snapshot = parent_snapshots
                .iter()
                .find(|snapshot| snapshot.table == parent_table)
                .ok_or_else(|| {
                    format!(
                        "table '{}' relationship '{}': parent table '{}' has not been generated \
                         (relationship derive needs the parent earlier in the FK order)",
                        table_name, rel.pk, parent_table
                    )
                })?;
            let key_index = snapshot
                .column_order
                .iter()
                .position(|name| name == parent_key)
                .ok_or_else(|| {
                    format!(
                        "table '{}' relationship '{}': parent column '{}' not found in table '{}'",
                        table_name, rel.pk, parent_key, parent_table
                    )
                })?;
            if !index_of.contains_key(rel.pk.as_str()) {
                return Err(format!(
                    "table '{}' relationship '{}': relationship derive needs FK column '{}' in this table",
                    table_name, rel.pk, rel.pk
                ));
            }
            let mut wanted: Vec<(String, usize)> = Vec::new();
            for derive in &rel.derive {
                let expr = crate::synth::expr::Expr::parse(&derive.expr).map_err(|e| {
                    format!(
                        "table '{}' relationship '{}': derive '{}': expression '{}' rejected: {}",
                        table_name, rel.pk, derive.column, derive.expr, e
                    )
                })?;
                for name in expr.referenced_columns() {
                    let Some(parent_column) = name.strip_prefix("parent.") else {
                        continue;
                    };
                    if wanted.iter().any(|(existing, _)| existing == &name) {
                        continue;
                    }
                    let column_index = snapshot
                        .column_order
                        .iter()
                        .position(|candidate| candidate == parent_column)
                        .ok_or_else(|| {
                            format!(
                                "table '{}' relationship '{}': derive '{}' references unknown parent column '{}.{}'",
                                table_name, rel.pk, derive.column, parent_table, parent_column
                            )
                        })?;
                    wanted.push((name, column_index));
                }
                parsed.insert(derive.column.as_str(), expr);
            }
            for (name, column_index) in wanted {
                let mut by_key: HashMap<Value, Value> = HashMap::new();
                for parent_row in snapshot.rows {
                    let key = parent_row.get(key_index).cloned().unwrap_or(Value::Null);
                    // SQL semantics: a NULL key never joins. Indexing the
                    // NULL-keyed row would let a NULL child FK "find" this
                    // row and derive from it.
                    if key.is_null() {
                        continue;
                    }
                    let cell = parent_row.get(column_index).cloned().unwrap_or(Value::Null);
                    by_key.insert(key, cell);
                }
                cross_columns.insert(name, by_key);
            }
            if cross_fk.is_some() {
                return Err(format!(
                    "table '{}': at most one relationship may carry derive rules",
                    table_name
                ));
            }
            cross_fk = Some(rel.pk.clone());
        }
        let cross = if cross_columns.is_empty() {
            None
        } else {
            Some(ParentSnapshot {
                fk_column: cross_fk.expect("checked above"),
                columns: cross_columns,
            })
        };

        // Repeatedly take whatever is ready; `n` is tiny and this keeps the
        // dependency rule readable. Targets come from both the table-level
        // and the relationship-level derive lists (#117); a `parent.<col>`
        // reference is never a derive target, so it counts as ready.
        let targets: Vec<&str> = parsed.keys().copied().collect();
        let mut ordered: Vec<&str> = Vec::with_capacity(targets.len());
        let mut done: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut progress = true;
        while progress {
            progress = false;
            for name in &targets {
                if done.contains(name) {
                    continue;
                }
                let Some(expr) = parsed.get(name) else {
                    continue;
                };
                let ready = expr.referenced_columns().iter().all(|referenced| {
                    !parsed.contains_key(referenced.as_str()) || done.contains(referenced.as_str())
                });
                if ready {
                    ordered.push(name);
                    done.insert(name);
                    progress = true;
                }
            }
        }

        if ordered.len() != targets.len() {
            let mut unresolved: Vec<&str> = targets
                .into_iter()
                .filter(|name| !done.contains(name))
                .collect();
            unresolved.sort_unstable();
            return Err(format!(
                "table '{}': derive rules form a cycle involving {}",
                table_name,
                unresolved.join(", ")
            ));
        }

        // Referenced columns must exist in this table; `.` used to be
        // rejected by the expression grammar, but #117 adds `parent.<col>`,
        // which resolves through the parent snapshot instead.
        for (target, expr) in &parsed {
            for name in expr.referenced_columns() {
                if name.starts_with("parent.") {
                    continue;
                }
                if !index_of.contains_key(name.as_str()) {
                    return Err(format!(
                        "table '{}' derive '{}': unknown column '{}'",
                        table_name, target, name
                    ));
                }
            }
            if !index_of.contains_key(target) {
                return Err(format!(
                    "table '{}' derive '{}': unknown target column",
                    table_name, target
                ));
            }
        }

        let mut steps = Vec::with_capacity(ordered.len());
        for target in ordered {
            let Some(&index) = index_of.get(target) else {
                return Err(format!(
                    "table '{}': derive target '{}' vanished",
                    table_name, target
                ));
            };
            let expr = parsed.get(target).cloned().ok_or_else(|| {
                format!("table '{}': derive '{}' was not parsed", table_name, target)
            })?;
            let column_model = model.columns.get(target);
            let expr_ty = expr.infer_type();
            let bool_target = is_bool_target(column_model);
            // Issue #94 compatibility check at plan time: the expression's
            // static type and the target's trained shape must agree. Unknown
            // static types stay legal here; the runtime check still rejects
            // actual mismatches.
            match (expr_ty, bool_target) {
                (crate::synth::expr::Ty::Bool, false) => {
                    return Err(format!(
                        "table '{}' derive '{}': boolean expression cannot fill a non-boolean target column; \
                         wrap it in if(...) or derive into a boolean column",
                        table_name, target
                    ));
                }
                (crate::synth::expr::Ty::Number | crate::synth::expr::Ty::String, true) => {
                    return Err(format!(
                        "table '{}' derive '{}': a boolean column cannot take a {} expression; \
                         compare it (e.g. `== 1`) or use if(...)",
                        table_name,
                        target,
                        match expr_ty {
                            crate::synth::expr::Ty::Number => "numeric",
                            _ => "string",
                        }
                    ));
                }
                _ => {}
            }
            steps.push(DeriveStep {
                column: target.to_string(),
                index,
                expr,
                is_integer: column_model.and_then(|column| column.rounding) == Some(0),
                scale: column_model.and_then(|column| column.decimal_scale),
                is_bool_output: expr_ty == crate::synth::expr::Ty::Bool,
                is_string_output: expr_ty == crate::synth::expr::Ty::String,
            });
        }

        Ok(DerivePlan {
            table_name: table_name.to_string(),
            index_of: index_of
                .iter()
                .map(|(name, index)| (name.to_string(), *index))
                .collect(),
            steps,
            cross,
        })
    }

    fn apply_to_row(&self, row: &mut [Value]) -> Result<(), String> {
        use rust_decimal::prelude::ToPrimitive;

        for step in &self.steps {
            let lookup = |name: &str| -> Option<Value> {
                if let (Some(cross), true) = (self.cross.as_ref(), name.starts_with("parent.")) {
                    // A NULL FK has no parent row: the qualified name
                    // behaves like SQL NULL (unknown-column contract).
                    // Short-circuit before the by_key lookup so a
                    // NULL-keyed snapshot row (if any slipped in) can
                    // never satisfy the join.
                    let fk = self
                        .index_of
                        .get(&cross.fk_column)
                        .and_then(|index| row.get(*index))?;
                    if fk.is_null() {
                        return None;
                    }
                    return cross
                        .columns
                        .get(name)
                        .and_then(|by_key| by_key.get(fk))
                        .cloned();
                }
                self.index_of
                    .get(name)
                    .and_then(|index| row.get(*index))
                    .cloned()
            };

            // Issue #94: a Bool-typed expression fills a boolean target with
            // the trained text literals ("true"/"false"), the same carrier a
            // real BOOLEAN column uses end to end. NULL in a boolean
            // expression evaluates to `false` (the predicate convention),
            // which keeps the target's two-level dictionary intact.
            if step.is_bool_output {
                let flag = step.expr.eval_bool(&lookup).map_err(|error| {
                    format!(
                        "table '{}' derive '{}': {}",
                        self.table_name, step.column, error
                    )
                })?;
                row[step.index] = Value::String(flag.to_string());
                continue;
            }

            // Issue #117: string-function expressions write text directly;
            // NULL propagates with the same three-valued-logic contract as
            // the numeric path (stage 6 recomputes the target, so a NULL
            // input yields a NULL output).
            if step.is_string_output {
                let text = step.expr.eval_str(&lookup);
                let value = match text {
                    Ok(value) => value,
                    Err(crate::synth::expr::ExprError::NullResult) => {
                        row[step.index] = Value::Null;
                        continue;
                    }
                    Err(error) => {
                        return Err(format!(
                            "table '{}' derive '{}': {}",
                            self.table_name, step.column, error
                        ));
                    }
                };
                row[step.index] = Value::String(value);
                continue;
            }

            let evaluated = step.expr.eval_decimal(&lookup);

            let value = match evaluated {
                Ok(value) => value,
                // SQL three-valued logic: a NULL input makes the expression
                // NULL, and stage 6 recomputes the target unconditionally, so
                // the target becomes NULL as well. Aborting here would make
                // `total = price * qty` unusable on any table whose inputs
                // carry a `null_rate`. Division by zero and type errors stay
                // fatal: those are configuration mistakes, not NULL input.
                Err(crate::synth::expr::ExprError::NullResult) => {
                    row[step.index] = Value::Null;
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "table '{}' derive '{}': {}",
                        self.table_name, step.column, error
                    ));
                }
            };

            let number = if step.is_integer {
                let rounded = value.round();
                let as_i64 = rounded.to_i64().ok_or_else(|| {
                    format!(
                        "table '{}' derive '{}': result {} does not fit an integer column",
                        self.table_name, step.column, rounded
                    )
                })?;
                Value::Number(as_i64.into())
            } else {
                let as_f64 = value.to_f64().ok_or_else(|| {
                    format!(
                        "table '{}' derive '{}': result {} is out of range for a double",
                        self.table_name, step.column, value
                    )
                })?;
                let quantized = match step.scale {
                    Some(scale) => quantize(as_f64, scale),
                    None => as_f64,
                };
                serde_json::Number::from_f64(quantized)
                    .map(Value::Number)
                    .ok_or_else(|| {
                        format!(
                            "table '{}' derive '{}': result {} is not a finite number",
                            self.table_name, step.column, quantized
                        )
                    })?
            };
            row[step.index] = number;
        }

        Ok(())
    }

    fn apply_to_rows(&self, rows: &mut [Vec<Value>]) -> Result<(), String> {
        for row in rows.iter_mut() {
            self.apply_to_row(row)?;
        }
        Ok(())
    }
}

/// Resolve a rules literal into the numeric domain the marginal was fitted on:
/// a plain number for numerical columns, epoch seconds for datetime ones.
fn literal_in_marginal_domain(
    table_name: &str,
    col_name: &str,
    literal: &str,
    column_model: Option<&crate::synth::model::ColumnModel>,
) -> Result<f64, String> {
    let Some(column_model) = column_model else {
        return Err(format!(
            "table '{}' column '{}': no trained column model, cannot condition on '{}'",
            table_name, col_name, literal
        ));
    };

    if matches!(
        column_model.logical_type,
        crate::synth::model::LogicalType::Datetime
    ) {
        let format = column_model.datetime_format.as_deref();
        let value = Value::String(literal.to_string());
        return datetime_literal_epoch(&value, format).ok_or_else(|| {
            format!(
                "table '{}' column '{}': cannot read '{}' as a datetime{}",
                table_name,
                col_name,
                literal,
                format
                    .map(|f| format!(" with format '{}'", f))
                    .unwrap_or_default()
            )
        });
    }

    literal.parse::<f64>().map_err(|_| {
        format!(
            "table '{}' column '{}': '{}' is not a number",
            table_name, col_name, literal
        )
    })
}

/// A `fixed_range` endpoint, which may be a YAML number or a quoted string.
fn range_endpoint_in_marginal_domain(
    table_name: &str,
    col_name: &str,
    endpoint: &serde_json::Value,
    column_model: Option<&crate::synth::model::ColumnModel>,
) -> Result<f64, String> {
    match endpoint {
        serde_json::Value::Number(number) => number.as_f64().ok_or_else(|| {
            format!(
                "table '{}' column '{}': fixed_range endpoint {} is not a finite number",
                table_name, col_name, number
            )
        }),
        serde_json::Value::String(text) => {
            literal_in_marginal_domain(table_name, col_name, text, column_model)
        }
        other => Err(format!(
            "table '{}' column '{}': fixed_range endpoint {} must be a number or a string",
            table_name, col_name, other
        )),
    }
}

/// Uniforms to pin the copula draw to, one vector per conditional column.
///
/// `mode: copula_conditional` means "draw the other columns *given* this
/// column". `fixed` pins the same quantile for every row; `fixed_range` draws
/// a quantile uniformly inside `[F(low), F(high)]`, which turns the column's
/// marginal into its truncation to the range (issue #68).
fn conditional_pins(
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    column_order: &[String],
    row_count: usize,
    config: &GeneratorConfig,
) -> Result<Vec<(usize, Vec<f64>)>, String> {
    let mut pins = Vec::new();

    for (col_idx, col_name) in column_order.iter().enumerate() {
        let Some(column_rule) = rule.columns.get(col_name) else {
            continue;
        };
        if column_rule.mode != ColumnMode::CopulaConditional {
            continue;
        }

        let column_model = model.columns.get(col_name);
        let Some(marginal) = column_model.map(|column| &column.marginal) else {
            return Err(format!(
                "table '{}' column '{}': mode 'copula_conditional' needs a trained column model",
                table_name, col_name
            ));
        };
        if matches!(marginal, crate::synth::marginal::Marginal::Categorical(_)) {
            return Err(format!(
                "table '{}' column '{}': mode 'copula_conditional' needs an invertible numeric marginal; a categorical column has no CDF",
                table_name, col_name
            ));
        }

        let uniforms: Vec<f64> = if let Some(fixed) = &column_rule.fixed {
            let value = literal_in_marginal_domain(table_name, col_name, fixed, column_model)?;
            vec![clamp_unit(marginal.cdf(value)); row_count]
        } else if let Some(range) = &column_rule.fixed_range {
            let low =
                range_endpoint_in_marginal_domain(table_name, col_name, &range[0], column_model)?;
            let high =
                range_endpoint_in_marginal_domain(table_name, col_name, &range[1], column_model)?;
            let low_u = clamp_unit(marginal.cdf(low));
            let high_u = clamp_unit(marginal.cdf(high));
            if high_u <= low_u {
                return Err(format!(
                    "table '{}' column '{}': fixed_range covers no probability mass in the trained marginal; the range lies outside the observed values",
                    table_name, col_name
                ));
            }
            // Independent stream per column, so pinning does not disturb any
            // other column's draws.
            let mut rng = column_value_rng(config.seed, table_name, col_name, "range");
            (0..row_count)
                .map(|_| clamp_unit(low_u + rng.gen::<f64>() * (high_u - low_u)))
                .collect()
        } else {
            return Err(format!(
                "table '{}' column '{}': mode 'copula_conditional' needs a 'fixed' value or a 'fixed_range'",
                table_name, col_name
            ));
        };

        pins.push((col_idx, uniforms));
    }

    Ok(pins)
}

fn clamp_unit(value: f64) -> f64 {
    const EPS: f64 = 1e-12;
    value.clamp(EPS, 1.0 - EPS)
}

fn apply_column_value_overrides(
    rows: &mut [Vec<Value>],
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    model: &TableModel,
    column_order: &[String],
    config: &GeneratorConfig,
    referenced_targets: &std::collections::HashSet<String>,
) -> Result<(), String> {
    for (col_idx, col_name) in column_order.iter().enumerate() {
        let Some(column_rule) = rule.columns.get(col_name) else {
            continue;
        };
        if !column_rule.has_column_override() {
            continue;
        }

        // The frozen validation matrix (V3/V4) covers fixed/values; this
        // generator-side guard keeps fixed_range (and any caller that skips
        // validate) from silently corrupting referential integrity.
        let key = format!("{}.{}", table_name, col_name);
        let is_referenced = referenced_targets.contains(&key);
        let is_fk = rule.relationships.iter().any(|r| &r.pk == col_name);
        if is_referenced || is_fk {
            return Err(format!(
                "table '{}' column '{}': fixed/values/fixed_range cannot be applied to a column that participates in a relationship",
                table_name, col_name
            ));
        }

        if column_rule.mode == ColumnMode::CopulaConditional {
            // The value already comes from the conditional copula draw (the
            // phase-4 rejection path must not redraw it). `fixed` is rewritten
            // with the exact literal so typo-level float drift cannot leak
            // into a partition key; it consumes no randomness.
            if let Some(fixed) = &column_rule.fixed {
                let value = typed_literal(fixed, model.columns.get(col_name));
                for row in rows.iter_mut() {
                    row[col_idx] = value.clone();
                }
            }
            continue;
        }

        if let Some(fixed) = &column_rule.fixed {
            let value = typed_literal(fixed, model.columns.get(col_name));
            for row in rows.iter_mut() {
                row[col_idx] = value.clone();
            }
        } else if let Some(pool) = &column_rule.values {
            if value_pool_is_empty(pool) {
                return Err(format!(
                    "table '{}' column '{}': 'values' pool is empty",
                    table_name, col_name
                ));
            }
            let mut rng = column_value_rng(config.seed, table_name, col_name, "values");
            for row in rows.iter_mut() {
                let pick = sample_value_pool(pool, &mut rng);
                row[col_idx] = typed_literal(&pick, model.columns.get(col_name));
            }
        } else if let Some(range) = &column_rule.fixed_range {
            apply_fixed_range(
                rows,
                table_name,
                col_name,
                col_idx,
                model.columns.get(col_name),
                range,
                config,
            )?;
        }
    }
    Ok(())
}

fn typed_literal(literal: &str, column_model: Option<&crate::synth::model::ColumnModel>) -> Value {
    let numerical = column_model
        .map(|c| matches!(c.logical_type, crate::synth::model::LogicalType::Numerical))
        .unwrap_or(false);
    if numerical {
        numeric_value_or_string(literal.to_string())
    } else {
        Value::String(literal.to_string())
    }
}

fn value_pool_is_empty(pool: &ValuePool) -> bool {
    match pool {
        ValuePool::Weighted(weights) => weights.is_empty(),
        ValuePool::Uniform(values) => values.is_empty(),
    }
}

fn sample_value_pool(pool: &ValuePool, rng: &mut rand::rngs::StdRng) -> String {
    match pool {
        ValuePool::Uniform(values) => {
            let idx = ((rng.gen::<f64>() * values.len() as f64) as usize).min(values.len() - 1);
            values[idx].clone()
        }
        ValuePool::Weighted(weights) => {
            let total: f64 = weights.values().sum();
            let target = rng.gen::<f64>() * total;
            let mut acc = 0.0;
            for (value, weight) in weights {
                acc += *weight;
                if target < acc {
                    return value.clone();
                }
            }
            weights.keys().next_back().cloned().unwrap_or_default()
        }
    }
}

fn apply_fixed_range(
    rows: &mut [Vec<Value>],
    table_name: &str,
    col_name: &str,
    col_idx: usize,
    column_model: Option<&crate::synth::model::ColumnModel>,
    range: &[Value; 2],
    config: &GeneratorConfig,
) -> Result<(), String> {
    // A categorical marginal maps uniforms to category indices, not to a
    // numeric value axis, so rejection against [low, high] is meaningless.
    if matches!(
        column_model.map(|c| &c.marginal),
        Some(crate::synth::marginal::Marginal::Categorical(_))
    ) {
        return Err(format!(
            "table '{}' column '{}': fixed_range needs an invertible numeric marginal but the column is categorical; use a value pool or a numeric marginal",
            table_name, col_name
        ));
    }

    // A datetime column with a stored format generates *text*, so the range
    // check must convert both sides to epoch seconds instead of comparing the
    // formatted strings lexicographically.
    let datetime_format = column_model
        .filter(|c| matches!(c.logical_type, crate::synth::model::LogicalType::Datetime))
        .and_then(|c| c.datetime_format.as_deref());

    let mut rng = column_value_rng(config.seed, table_name, col_name, "range");
    let mut total_attempts = 0usize;
    const MAX_ATTEMPTS_PER_VALUE: usize = 10_000;

    for row in rows.iter_mut() {
        let mut accepted = false;
        for _ in 0..MAX_ATTEMPTS_PER_VALUE {
            total_attempts += 1;
            let candidate = gen_column_value(
                column_model,
                rng.gen::<f64>(),
                config.enforce_min_max_values,
            );
            match value_in_range(&candidate, range, datetime_format) {
                Some(true) => {
                    row[col_idx] = candidate;
                    accepted = true;
                    break;
                }
                Some(false) => continue,
                None => {
                    return Err(format!(
                        "table '{}' column '{}': fixed_range endpoints are not comparable with the generated values",
                        table_name, col_name
                    ));
                }
            }
        }
        if !accepted {
            return Err(format!(
                "table '{}' column '{}': fixed_range rejection exceeded {} draws for one value; the range is likely empty or nearly degenerate",
                table_name, col_name, MAX_ATTEMPTS_PER_VALUE
            ));
        }
    }

    if total_attempts > 0 {
        let quality = rows.len() as f64 / total_attempts as f64;
        if quality < 0.01 {
            return Err(format!(
                "table '{}' column '{}': fixed_range acceptance is {:.2}% (below 1%); use mode: copula_conditional instead of rejection",
                table_name,
                col_name,
                quality * 100.0
            ));
        }
    }
    Ok(())
}

/// Closed-interval check for rejection mode. A datetime column with a stored
/// format is compared in epoch seconds, the same domain `copula_conditional`
/// uses, so a value on the end date is not rejected merely because its text
/// sorts after a date-only endpoint.
fn value_in_range(
    value: &Value,
    range: &[Value; 2],
    datetime_format: Option<&str>,
) -> Option<bool> {
    let compare = |a: &Value, b: &Value| -> Option<Ordering> {
        match datetime_format {
            Some(format) => {
                let x = datetime_literal_epoch(a, Some(format))?;
                let y = datetime_literal_epoch(b, Some(format))?;
                x.partial_cmp(&y)
            }
            None => {
                let x = value_as_f64(a)?;
                let y = value_as_f64(b)?;
                x.partial_cmp(&y)
            }
        }
    };
    let low_ok = compare(&range[0], value)?;
    let high_ok = compare(value, &range[1])?;
    Some(low_ok != Ordering::Greater && high_ok != Ordering::Greater)
}

/// Epoch seconds for a datetime literal or generated value. The column's own
/// format wins; a generic ISO-ish shape is accepted as a fallback so
/// `"2026-01-31"` works on a `%Y-%m-%d %H:%M:%S` column. A bare number is
/// already epoch seconds, which is how `copula_conditional` reads endpoints.
fn datetime_literal_epoch(literal: &Value, format: Option<&str>) -> Option<f64> {
    if literal.is_number() {
        return literal.as_f64();
    }
    crate::synth::datetime::parse_to_epoch(literal, format)
        .or_else(|| crate::synth::datetime::parse_to_epoch(literal, None))
}

fn value_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn fk_edges(rules: &SynthRules) -> Vec<(String, String)> {
    let known: std::collections::HashSet<&str> =
        rules.tables.iter().map(|t| t.name.as_str()).collect();
    let mut edges = Vec::new();
    for t in &rules.tables {
        for r in &t.relationships {
            for ref_str in &r.references {
                let parts: Vec<&str> = ref_str.split('.').collect();
                if parts.len() == 2 && known.contains(parts[0]) {
                    // 边语义 (from, to) = from 先于 to：父表必须先生成
                    edges.push((parts[0].to_string(), t.name.clone()));
                }
            }
        }
    }
    edges
}

fn parent_categorical<'a>(
    models: &'a HashMap<String, TableModel>,
    ref_str: &str,
) -> Option<&'a crate::synth::marginal::CategoricalParams> {
    let (table, col) = ref_str.split_once('.')?;
    match models.get(table)?.columns.get(col).map(|c| &c.marginal) {
        Some(crate::synth::marginal::Marginal::Categorical(p)) => Some(p),
        _ => None,
    }
}

/// Warning text for a `unique: true` modeled relationship whose learned
/// cardinality distribution contains fan-outs above one: generation will
/// silently truncate every such parent to a single child (issue #89/#72
/// AC3). This is the *only* point where the 1:1 promise and the observed
/// data meet — the child FK need not be the child's primary key, so the
/// check deliberately ignores `model.pk` (the earlier train-side pk-only
/// warning missed non-PK `unique: true` relationships entirely and misfired
/// on PK-shaped FKs that rules-draft would never mark unique). Returns the
/// text without the `warning: ` prefix, or `None` when the distribution is
/// already 1:1-shaped.
fn unique_truncation_warning(
    table_name: &str,
    column: &str,
    distribution: &crate::synth::cardinality::CardinalityDist,
) -> Option<String> {
    let max_fanout = distribution.counts.keys().next_back().copied()?;
    if max_fanout <= 1 {
        return None;
    }
    Some(format!(
        "table '{}' relationship '{}': the learned cardinality has fan-outs up to {}, \
         but the relationship is unique; every parent is truncated to at most one child \
         (rows are dropped, not rejected) — set unique: false to reproduce the fan-out",
        table_name, column, max_fanout
    ))
}

fn build_rel_pools(
    table_name: &str,
    rule: &crate::synth::rules::TableRule,
    column_pools: &HashMap<String, Vec<Value>>,
    models: &HashMap<String, TableModel>,
    strategy: SelectionStrategy,
    row_count: usize,
) -> Result<Vec<RelPool>, String> {
    let mut rel_pools = Vec::new();
    for rel in &rule.relationships {
        let ref_str = rel
            .references
            .first()
            .ok_or_else(|| format!("relationship '{}' has no references", rel.pk))?;

        let (pool, rel_strategy, unique) = match &rel.pool_strategy {
            PoolStrategy::Fixed { values } => {
                let raw: Vec<Value> = values.iter().map(|v| Value::String(v.clone())).collect();
                let pool = if strategy == SelectionStrategy::Weighted {
                    FkPool::from_observed_weights(raw, None)
                } else {
                    FkPool::new(raw)
                };
                (pool, strategy, false)
            }
            PoolStrategy::Projection { unique } | PoolStrategy::Generated { unique } => {
                let values = column_pools.get(ref_str).ok_or_else(|| {
                    format!(
                        "table '{}' references '{}' but that table.column was not generated \
                         first; add a rule and model for it",
                        table_name, ref_str
                    )
                })?;
                let pool = if strategy == SelectionStrategy::Weighted {
                    FkPool::from_observed_weights(
                        values.clone(),
                        parent_categorical(models, ref_str),
                    )
                } else {
                    FkPool::new(values.clone())
                };
                (pool, strategy, *unique)
            }
            PoolStrategy::Density => {
                // Issue #89 S2b: weight each parent-pool value by the child
                // table's own trained marginal for the FK column. Boundary
                // midpoint masses turn the continuous (or empirical) CDF into
                // per-pool-value weights; out-of-window values collapse to the
                // floor and all-floor vectors fall back to uniform draws.
                // The pool carries Weighted itself: a density FK must sample
                // by weight even under a Uniform/Zipf table strategy.
                let values = column_pools.get(ref_str).ok_or_else(|| {
                    format!(
                        "table '{}' references '{}' but that table.column was not generated \
                         first; add a rule and model for it",
                        table_name, ref_str
                    )
                })?;
                let (weights, warning) =
                    density_weights_with_warning(models, table_name, &rel.pk, values);
                if let Some(warning) = warning {
                    eprintln!("warning: {warning}");
                }
                (
                    FkPool::from_weighted_values(values.clone(), weights),
                    SelectionStrategy::Weighted,
                    false,
                )
            }
        };

        let pool_size = pool.len();

        // Unique-FK preflight (known-limitation #5), hoisted out of the
        // per-row loop. The pool holds the parent table's *generated* values,
        // so its size is bounded by the parent's row count, not by what train
        // observed. The parent column's own observed capacity (Ecdf knots /
        // categorical levels / trained sample size) says whether retraining
        // with a larger --sample can actually grow the pool.
        if unique {
            let child_p_null = rule
                .columns
                .get(&rel.pk)
                .and_then(|c| c.null_rate)
                .unwrap_or(0.0);
            let unique_demand = (row_count as f64 * (1.0 - child_p_null)).ceil() as usize;
            if unique_demand > pool_size {
                let (parent_table, parent_col) = match ref_str.split_once('.') {
                    Some(pair) => pair,
                    None => (ref_str.as_str(), ""),
                };
                let observed = parent_observed_capacity(models, parent_table, parent_col);
                let hint = match observed {
                    Some(capacity) if capacity >= unique_demand => format!(
                        "; the parent column observed {capacity} distinct value(s) at train \
                         time, so increasing the parent table's row count in the rules \
                         will grow the pool"
                    ),
                    Some(capacity) => format!(
                        "; the parent column itself only observed {capacity} distinct \
                         value(s) at train time — increase train --sample and retrain to \
                         widen it"
                    ),
                    None => String::new(),
                };
                return Err(format!(
                    "table '{}': unique FK '{}' requests {} unique value(s) but its parent \
                     pool '{}' holds only {} generated value(s){} — or set unique: false, \
                     or give the parent key an explicit values pool",
                    table_name, rel.pk, unique_demand, ref_str, pool_size, hint
                ));
            }
        }

        rel_pools.push(RelPool {
            column: rel.pk.clone(),
            pool,
            strategy: rel_strategy,
            unique,
            pool_size,
        });
    }
    Ok(rel_pools)
}

/// Per-value weights for `pool_strategy: !density` (issue #89 S2b). Each
/// parent-pool value gets the child FK column's trained probability mass in
/// the boundary-midpoint cell around it:
///
/// ```text
/// mass_i = CDF((v_i + v_{i+1}) / 2) - CDF((v_{i-1} + v_i) / 2)
/// ```
///
/// with the outer boundaries at ±0.5 around the first/last pool value. This
/// turns any continuous or empirical marginal into discrete pool weights, so
/// FK draws track the child's observed parent distribution. Values outside
/// the child's training window (CDF differences under the floor) collapse to
/// the floor weight; an all-floor vector lets `weighted_index` fall back to
/// uniform, which keeps a child that never observed the parent's range
/// drawable.
fn density_weights_with_warning(
    models: &HashMap<String, TableModel>,
    child_table: &str,
    fk_column: &str,
    pool_values: &[Value],
) -> (Vec<f64>, Option<String>) {
    const WEIGHT_FLOOR: f64 = 1e-9;

    let marginal = models
        .get(child_table)
        .and_then(|m| m.columns.get(fk_column))
        .map(|c| &c.marginal);

    // Categorical marginals carry no usable CDF (their atoms are the
    // dictionary levels), so density weighting matches the pool against the
    // trained dictionary in string form (profile.rs stores top_values as
    // strings) and reuses the trained level weights directly. This is what
    // keeps low-cardinality numeric FKs from degrading to uniform draws.
    if let Some(crate::synth::marginal::Marginal::Categorical(categorical)) = marginal {
        let weight_by_level: HashMap<&str, f64> = categorical
            .values
            .iter()
            .zip(categorical.weights.iter())
            .map(|(level, weight)| (level.as_str(), *weight))
            .collect();
        let weights: Vec<f64> = pool_values
            .iter()
            .map(|v| {
                let key = value_key(v);
                weight_by_level
                    .get(key.as_str())
                    .copied()
                    .unwrap_or(WEIGHT_FLOOR)
            })
            .collect();
        let all_floored = weights.iter().all(|w| *w <= WEIGHT_FLOOR);
        let warning = all_floored.then(|| {
            format!(
                "pool_strategy !density on '{}.{}': no trained density mass overlaps the \
                 parent pool, falling back to uniform draws",
                child_table, fk_column
            )
        });
        return (weights, warning);
    }

    // Numeric axis of the pool values; a non-numeric pool falls back to
    // uniform (all-floor) rather than guessing an ordering.
    let mut sorted: Vec<f64> = pool_values.iter().filter_map(value_as_f64).collect();
    if sorted.is_empty() {
        let warning = (!pool_values.is_empty()).then(|| {
            format!(
                "pool_strategy !density on '{}.{}': the parent pool is non-numeric, \
                 falling back to uniform draws",
                child_table, fk_column
            )
        });
        return (vec![WEIGHT_FLOOR; pool_values.len()], warning);
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sorted.dedup();

    let cdf = |x: f64| match marginal {
        Some(m) => m.cdf(x),
        None => 0.0,
    };
    let cdf_left = |x: f64| match marginal {
        Some(m) => m.cdf_left(x),
        None => 0.0,
    };

    let weights: Vec<f64> = sorted
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let lower = if i == 0 {
                cdf_left(v - 0.5)
            } else {
                cdf((v + sorted[i - 1]) / 2.0)
            };
            let upper = if i + 1 == sorted.len() {
                cdf(v + 0.5)
            } else {
                cdf((v + sorted[i + 1]) / 2.0)
            };
            (upper - lower).max(WEIGHT_FLOOR)
        })
        .collect();

    // Map weights back to the pool's original (unsorted) order.
    let mut weight_by_key: HashMap<String, f64> = HashMap::with_capacity(sorted.len());
    for (i, &v) in sorted.iter().enumerate() {
        weight_by_key.insert(format!("{v}"), weights[i]);
    }
    let mapped: Vec<f64> = pool_values
        .iter()
        .map(|v| {
            value_as_f64(v)
                .and_then(|x| weight_by_key.get(&format!("{x}")).copied())
                .unwrap_or(WEIGHT_FLOOR)
        })
        .collect();

    // Every value floored: the density declaration could not shape the draw
    // (typically no trained marginal or a disjoint support), so the pool is
    // effectively uniform. Say so instead of degrading silently.
    let all_floored = mapped.iter().all(|w| *w <= WEIGHT_FLOOR);
    let warning = all_floored.then(|| {
        format!(
            "pool_strategy !density on '{}.{}': no trained density mass overlaps the \
             parent pool, falling back to uniform draws",
            child_table, fk_column
        )
    });
    (mapped, warning)
}

/// Observed distinct-value capacity of a parent key column at train time:
/// categorical levels, Ecdf knots, or (for continuous marginals) the training
/// sample size. `None` when the model or column is missing.
fn parent_observed_capacity(
    models: &HashMap<String, TableModel>,
    parent_table: &str,
    parent_column: &str,
) -> Option<usize> {
    let model = models.get(parent_table)?;
    let column = model.columns.get(parent_column)?;
    match &column.marginal {
        crate::synth::marginal::Marginal::Categorical(p) => Some(p.values.len()),
        crate::synth::marginal::Marginal::Ecdf(p) => Some(p.knots.len()),
        _ => model.provenance.trained_rows,
    }
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use crate::synth::cardinality::CardinalityDist;
    use crate::synth::marginal::{
        CategoricalParams, EcdfParams, Marginal, NormalParams, UniformParams,
    };
    use crate::synth::model::{ColumnModel, CopulaInfo, LogicalType, Provenance};
    use crate::synth::pii::PiiProvider;
    use crate::synth::rules::{CardinalityMode, ColumnRule, Relationship, TableRule, ValuePool};
    use std::collections::BTreeMap;

    fn numerical_model(table: &str, column: &str, loc: f64, scale: f64) -> TableModel {
        numerical_model_trained(table, column, loc, scale, 5)
    }

    fn numerical_model_trained(
        table: &str,
        column: &str,
        loc: f64,
        scale: f64,
        trained_rows: usize,
    ) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams { loc, scale }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: Some(trained_rows),
            },
            pk: vec![column.to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    fn single_rule(table: &str, relationships: Vec<Relationship>) -> TableRule {
        TableRule {
            name: table.to_string(),
            columns: HashMap::new(),
            derive: vec![],
            branches: vec![],
            rows: None,
            relationships,
            strategy: TableStrategy::default(),
        }
    }

    fn config(tables: &[&str], rows: usize) -> GeneratorConfig {
        GeneratorConfig {
            rows_per_table: tables.iter().map(|t| (t.to_string(), rows)).collect(),
            seed: Some(42),
            enforce_min_max_values: true,
        }
    }

    fn int_key_model(table: &str, column: &str, loc: f64) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams { loc, scale: 1.0 }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![column.to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    #[test]
    fn generator_produces_correct_row_count() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("users", vec![])],
        };

        let config = config(&["users"], 50);

        let result = generate(&models, &rules, &config).unwrap();
        assert_eq!(result.tables.get("users").unwrap().len(), 50);
    }

    #[test]
    fn should_generate_per_table_row_counts_from_rules() {
        let models = HashMap::from([
            (
                "parent".to_string(),
                numerical_model("parent", "id", 0.0, 1.0),
            ),
            (
                "child".to_string(),
                numerical_model("child", "id", 0.0, 1.0),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(2);
        let mut child = single_rule("child", vec![]);
        child.rows = Some(5);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, child],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default()).unwrap();

        assert_eq!(result.tables.get("parent").unwrap().len(), 2);
        assert_eq!(result.tables.get("child").unwrap().len(), 5);
    }

    #[test]
    fn should_generate_null_for_all_null_column() {
        // An all-null training sample is kept in the model (so the generated
        // table keeps the column) but must emit NULL, not a degenerate constant.
        let mut model = numerical_model("t", "empty_num", 0.0, 0.0);
        model.columns.get_mut("empty_num").unwrap().null_rate = Some(1.0);
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let result = generate(&models, &rules, &config(&["t"], 6)).unwrap();
        let rows = result.tables.get("t").unwrap();
        assert_eq!(rows.len(), 6);
        assert!(
            rows.iter().all(|row| row[0].is_null()),
            "all-null column should generate NULL, got {:?}",
            rows.iter().map(|r| &r[0]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn should_not_null_out_a_zero_variance_column_with_values() {
        // A normal column whose sampled values are all identical has scale 0
        // but observed min/max: it must still emit that value, not NULL.
        let mut model = numerical_model("t", "constant", 5.0, 0.0);
        model.columns.get_mut("constant").unwrap().null_rate = Some(0.0);
        model.columns.get_mut("constant").unwrap().min = Some(5.0);
        model.columns.get_mut("constant").unwrap().max = Some(5.0);
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let result = generate(&models, &rules, &config(&["t"], 4)).unwrap();
        let rows = result.tables.get("t").unwrap();
        assert!(rows.iter().all(|row| row[0] == 5.0));
    }

    #[test]
    fn should_sample_referenced_columns_without_duplicates() {
        // Integer-keyed Uniform(0,100) over 40 rows: naive sampling collides
        // with near-certainty, and the value space is wide enough that
        // rejection-redraw can recover full uniqueness.
        fn int_key_model(table: &str, column: &str) -> TableModel {
            let mut columns = HashMap::new();
            columns.insert(
                column.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    rounding: Some(0),
                    datetime_epoch: None,
                    decimal_scale: None,
                    datetime_format: None,
                    marginal: Marginal::Uniform(crate::synth::marginal::UniformParams {
                        low: 0.0,
                        high: 100.0,
                    }),
                    ..Default::default()
                },
            );
            TableModel {
                version: 1,
                table: table.to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![column.to_string()],
                columns,
                copula: CopulaInfo {
                    column_order: vec![column.to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let mut models = HashMap::new();
        models.insert("parent".to_string(), int_key_model("parent", "id"));
        models.insert("child".to_string(), int_key_model("child", "id"));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(40);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "id".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default()).unwrap();

        let parent = result.tables.get("parent").unwrap();
        assert_eq!(parent.len(), 40);
        let distinct: std::collections::HashSet<String> =
            parent.iter().map(|r| r[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            40,
            "referenced parent keys must be unique, got {} distinct of {}",
            distinct.len(),
            parent.len()
        );
    }

    #[test]
    fn should_keep_fk_values_in_parent_pool_when_referenced_column_is_fk() {
        // 场景：b.a_id 引用 a.id，而 c 又引用 b.a_id。b.a_id 是被引用列，
        // 去重重抽必须仍从父池取样；若从 b.a_id 自身边际重抽，值会脱离
        // a.id 的值域，破坏引用完整性。
        let mut models = HashMap::new();
        models.insert("a".to_string(), int_key_model("a", "id", 1_000_000.0));
        models.insert("b".to_string(), int_key_model("b", "a_id", 0.0));
        models.insert("c".to_string(), int_key_model("c", "b_a_id", 0.0));

        let mut a_rule = single_rule("a", vec![]);
        a_rule.rows = Some(50);
        let mut b_rule = single_rule(
            "b",
            vec![Relationship {
                pk: "a_id".to_string(),
                references: vec!["a.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        b_rule.rows = Some(30);
        let mut c_rule = single_rule(
            "c",
            vec![Relationship {
                pk: "b_a_id".to_string(),
                references: vec!["b.a_id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        c_rule.rows = Some(10);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![a_rule, b_rule, c_rule],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default()).unwrap();

        let a_ids: std::collections::HashSet<String> = result.tables["a"]
            .iter()
            .map(|r| r[0].to_string())
            .collect();
        let b_a_id_idx = 0;
        for row in &result.tables["b"] {
            let v = &row[b_a_id_idx];
            assert!(
                a_ids.contains(&v.to_string()),
                "b.a_id value {} must stay within a.id values after dedup redraw",
                v
            );
        }
    }

    #[test]
    fn density_pool_strategy_tracks_child_trained_fk_distribution() {
        // Issue #89 S2b: `pool_strategy: !density` weights the parent pool
        // by the child's own trained marginal for the FK column. Fixture:
        // the child trained on parent ids concentrated in 1..100 (Ecdf
        // knots 1..100 uniform); the parent generates keys 1..200 uniformly.
        // A uniform pool draw would land near 100 on average; the density
        // draw must track the child's range and stay well below that.
        let mut parent_columns = HashMap::new();
        parent_columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Uniform(UniformParams {
                    low: 1.0,
                    high: 201.0,
                }),
                ..Default::default()
            },
        );
        let parent = TableModel {
            version: 1,
            table: "parent".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["id".to_string()],
            columns: parent_columns,
            copula: CopulaInfo {
                column_order: vec!["id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };

        // Child trained with parent_id mass on 1..100 only.
        let child_knots: Vec<f64> = (1..=100).map(f64::from).collect();
        let mut child_columns = HashMap::new();
        child_columns.insert(
            "parent_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Ecdf(EcdfParams { knots: child_knots }),
                ..Default::default()
            },
        );
        let child = TableModel {
            version: 1,
            table: "child".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["parent_id".to_string()],
            columns: child_columns,
            copula: CopulaInfo {
                column_order: vec!["parent_id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };

        let mut models = HashMap::new();
        models.insert("parent".to_string(), parent);
        models.insert("child".to_string(), child);

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(200);
        let mut child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "parent_id".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Density,
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        child_rule.rows = Some(2_000);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default()).unwrap();

        let fk_values: Vec<f64> = result.tables["child"]
            .iter()
            .map(|r| r[0].as_f64().unwrap())
            .collect();
        assert_eq!(fk_values.len(), 2_000);

        // FK integrity: every draw stays in the parent's generated pool.
        let parent_keys: std::collections::HashSet<String> = result.tables["parent"]
            .iter()
            .map(|r| r[0].to_string())
            .collect();
        for v in &fk_values {
            assert!(
                parent_keys.contains(&format!("{}", *v as i64))
                    || parent_keys.contains(&v.to_string()),
                "FK value {v} must be a generated parent key"
            );
        }

        // Density: the mean must sit near the child's trained midpoint (~50),
        // far below the pool midpoint (~100). A uniform pool draw averages
        // ~100 with tiny variance at n = 2000, so 80 is a safe separator.
        let mean: f64 = fk_values.iter().sum::<f64>() / fk_values.len() as f64;
        assert!(
            mean < 80.0,
            "density draw mean {mean:.1} must track the child-trained range \
             (midpoint ~50), not the pool midpoint (~100)"
        );
    }

    // Issue #89 S2b follow-up: a `!density` declaration that cannot be
    // honored (non-numeric pool, or every weight floored) degrades to uniform
    // draws, and the degradation must surface as a warning instead of being
    // swallowed.
    #[test]
    fn should_report_when_density_weights_degrade_to_uniform() {
        let models: HashMap<String, TableModel> = HashMap::new();

        // Non-numeric pool: nothing to order, full fallback.
        let strings = vec![Value::String("a".into()), Value::String("b".into())];
        let (weights, warning) = density_weights_with_warning(&models, "child", "fk", &strings);
        assert!(warning.is_some(), "non-numeric pool must produce a warning");
        assert!(
            weights.iter().all(|w| *w > 0.0),
            "fallback weights must be positive (uniform shape)"
        );

        // Numeric pool but no trained marginal: cdf is 0 everywhere, so every
        // weight floors and the draw silently degrades; that must warn too.
        let numbers = vec![Value::from(1), Value::from(2), Value::from(3)];
        let (weights, warning) = density_weights_with_warning(&models, "child", "fk", &numbers);
        assert!(
            warning.is_some(),
            "all-floor numeric pool must produce a warning"
        );
        assert!(weights.iter().all(|w| *w > 0.0));
    }

    #[test]
    fn should_not_warn_when_density_weights_are_meaningful() {
        let mut columns = HashMap::new();
        columns.insert(
            "fk".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Uniform(UniformParams {
                    low: 0.0,
                    high: 4.0,
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "child".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["fk".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("child".to_string(), model)]);

        let numbers = vec![Value::from(1), Value::from(2), Value::from(3)];
        let (_, warning) = density_weights_with_warning(&models, "child", "fk", &numbers);
        assert!(
            warning.is_none(),
            "meaningful density weights must not warn: {warning:?}"
        );
    }

    /// Re-review bug (PR #120): `Marginal::cdf` returns a constant 0 for
    /// Categorical, so a low-cardinality numeric FK with a trained
    /// categorical dictionary floored every `!density` weight and degraded
    /// to uniform draws. The pool values must be matched against the
    /// categorical dictionary (string form, the form profile.rs stores) and
    /// weighted by the trained level weights.
    #[test]
    fn should_weight_categorical_density_pool_by_trained_level_weights() {
        let mut columns = HashMap::new();
        columns.insert(
            "fk".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["10".to_string(), "20".to_string(), "30".to_string()],
                    weights: vec![0.7, 0.2, 0.1],
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "child".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["fk".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("child".to_string(), model)]);

        let pool = vec![Value::from(30), Value::from(10), Value::from(20)];
        let (weights, warning) = density_weights_with_warning(&models, "child", "fk", &pool);

        assert!(
            warning.is_none(),
            "overlapping categorical pool must not warn: {warning:?}"
        );
        // Weights keep the pool's original order (30, 10, 20) and follow the
        // trained weights (0.1, 0.7, 0.2) up to a shared scale.
        let total: f64 = weights.iter().sum();
        let normalized: Vec<f64> = weights.iter().map(|w| w / total).collect();
        for (got, want) in normalized.iter().zip([0.1, 0.7, 0.2]) {
            assert!(
                (got - want).abs() < 1e-9,
                "categorical density weights {normalized:?} must match trained [0.1, 0.7, 0.2]"
            );
        }
    }

    /// A `!density` pool whose values the trained categorical dictionary
    /// never observed must keep warning: the weights floor and the draw
    /// degrades to uniform.
    #[test]
    fn should_warn_when_categorical_density_pool_misses_all_trained_levels() {
        let mut columns = HashMap::new();
        columns.insert(
            "fk".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["10".to_string(), "20".to_string()],
                    weights: vec![0.6, 0.4],
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "child".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["fk".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("child".to_string(), model)]);

        let pool = vec![Value::from(900), Value::from(901)];
        let (weights, warning) = density_weights_with_warning(&models, "child", "fk", &pool);

        assert!(
            warning.is_some(),
            "no-overlap categorical pool must still warn: {warning:?}"
        );
        assert!(weights.iter().all(|w| *w > 0.0));
    }

    #[test]
    fn should_error_when_referenced_categorical_levels_cannot_cover_rows() {
        // 离散被引用列档位数 < 请求行数时唯一性在数学上不可达：
        // 必须 fail-fast 报错，而不是每行空转 1 万次重抽后静默留重。
        let mut columns = HashMap::new();
        columns.insert(
            "k".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["1".to_string(), "2".to_string(), "3".to_string()],
                    weights: vec![1.0 / 3.0; 3],
                }),
                ..Default::default()
            },
        );
        let parent = TableModel {
            version: 1,
            table: "parent".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["k".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["k".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let mut models = HashMap::new();
        models.insert("parent".to_string(), parent);
        models.insert("child".to_string(), int_key_model("child", "k", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(10);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "k".to_string(),
                references: vec!["parent.k".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("impossible uniqueness must error");
        assert!(
            err.contains("parent.k"),
            "error must name the column: {err}"
        );
    }

    #[test]
    fn should_error_when_referenced_fk_pool_cannot_cover_rows() {
        // 被引用列同时是 FK 列（链表场景）：其可去重的值来自父池。
        // 父池 distinct=2 而本表 5 行时唯一性不可达，必须 fail-fast。
        fn two_level_model(table: &str, column: &str) -> TableModel {
            let mut columns = HashMap::new();
            columns.insert(
                column.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    rounding: Some(0),
                    datetime_epoch: None,
                    decimal_scale: None,
                    datetime_format: None,
                    marginal: Marginal::Categorical(CategoricalParams {
                        values: vec!["1".to_string(), "2".to_string()],
                        weights: vec![0.5, 0.5],
                    }),
                    ..Default::default()
                },
            );
            TableModel {
                version: 1,
                table: table.to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![column.to_string()],
                columns,
                copula: CopulaInfo {
                    column_order: vec![column.to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let mut models = HashMap::new();
        models.insert("a".to_string(), two_level_model("a", "id"));
        models.insert("b".to_string(), two_level_model("b", "a_id"));
        models.insert("c".to_string(), int_key_model("c", "b_a_id", 0.0));

        let mut a_rule = single_rule("a", vec![]);
        a_rule.rows = Some(2);
        let mut b_rule = single_rule(
            "b",
            vec![Relationship {
                pk: "a_id".to_string(),
                references: vec!["a.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        b_rule.rows = Some(5);
        let c_rule = single_rule(
            "c",
            vec![Relationship {
                pk: "b_a_id".to_string(),
                references: vec!["b.a_id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![a_rule, b_rule, c_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("pool smaller than row count must error");
        assert!(err.contains("b.a_id"), "error must name the column: {err}");
    }

    #[test]
    fn should_error_when_referenced_column_value_space_is_exhausted() {
        // 值域塌缩（σ=0.01 取整后只剩 {0}）的被引用列：10k 次重抽也造不出
        // 第二个值，warn+留重复等于静默产出无法 FK 装载的数据，必须报错。
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 0.01,
                }),
                ..Default::default()
            },
        );
        let parent = TableModel {
            version: 1,
            table: "parent".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["id".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let mut models = HashMap::new();
        models.insert("parent".to_string(), parent);
        models.insert("child".to_string(), int_key_model("child", "id", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(200);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "id".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("exhausted value space must error");
        assert!(
            err.contains("parent.id"),
            "error must name the column: {err}"
        );
    }

    #[test]
    fn referenced_column_exhaustion_error_names_working_remedies() {
        // Issue #136: the redraw-exhaustion error used to end with "otherwise
        // set unique: false". `unique` only exists on a relationship's
        // pool_strategy and governs the *child* FK column, so on a referenced
        // parent key the advice cannot work — rules.rs V3 and the phase-4
        // guard reject every pinning field there anyway. The message must
        // point at the levers that do work: fewer rows for this table, or a
        // wider learned value space via a larger train --sample.
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 0.01,
                }),
                ..Default::default()
            },
        );
        let parent = TableModel {
            version: 1,
            table: "parent".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["id".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let mut models = HashMap::new();
        models.insert("parent".to_string(), parent);
        models.insert("child".to_string(), int_key_model("child", "id", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(200);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "id".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("exhausted value space must error");
        assert!(
            err.contains("parent.id"),
            "error must name the column: {err}"
        );
        assert!(
            !err.contains("unique: false"),
            "error must not suggest unique: false on a referenced parent key: {err}"
        );
        assert!(
            err.contains("--rows") && err.contains("train --sample"),
            "error should name the rows/retrain remedies: {err}"
        );
    }

    #[test]
    fn unique_fk_pool_exhaustion_error_scopes_unique_false_to_the_relationship() {
        // Issue #136: the draw-time FK-pool error ended with a bare
        // "set unique: false", which reads like advice about the parent key.
        // The flag that actually helps is this relationship's
        // pool_strategy `unique` (child-side reuse of parent keys), so the
        // message must say so and keep the parent-row remedy.
        //
        // The preflight demand estimate uses the rule null_rate, but a
        // referenced FK column has its effective null rate forced to 0, so
        // demand is underestimated and this draw-time error stays reachable:
        // b.a_id is referenced by c, b asks for 30 unique draws against a's
        // 3-value pool while the preflight only budgets 3 (30 * (1 - 0.9)).
        let mut models = HashMap::new();
        models.insert("a".to_string(), numerical_model("a", "id", 0.0, 1.0));
        models.insert("b".to_string(), int_key_model("b", "a_id", 0.0));

        let mut a_rule = single_rule("a", vec![]);
        a_rule.rows = Some(3);
        let mut b_columns = HashMap::new();
        b_columns.insert(
            "a_id".to_string(),
            ColumnRule {
                null_rate: Some(0.9),
                ..Default::default()
            },
        );
        let mut b_rule = single_rule(
            "b",
            vec![Relationship {
                pk: "a_id".to_string(),
                references: vec!["a.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: true },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        b_rule.rows = Some(30);
        b_rule.columns = b_columns;
        let c_rule = single_rule(
            "c",
            vec![Relationship {
                pk: "b_a_id".to_string(),
                references: vec!["b.a_id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![a_rule, b_rule, c_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("unique FK pool exhaustion must error");
        assert!(err.contains("exhausted its parent pool"), "error: {err}");
        assert!(
            err.contains("pool_strategy"),
            "error should scope unique: false to the relationship flag: {err}"
        );
        assert!(
            err.contains("parent table's row count"),
            "error should offer raising the parent row count: {err}"
        );
    }

    /// Single integer-key column model with an explicit [min, max] grid.
    fn int_range_model(table: &str, column: &str, min: f64, max: f64) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                min: Some(min),
                max: Some(max),
                null_rate: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: (min + max) / 2.0,
                    scale: (max - min) / 20.0,
                }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![column.to_string()],
            unique_columns: Vec::new(),
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            fk_cardinality: Default::default(),
        }
    }

    fn references_rule(table: &str, pk: &str, parent: &str) -> TableRule {
        single_rule(
            table,
            vec![Relationship {
                pk: pk.to_string(),
                references: vec![parent.to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        )
    }

    #[test]
    fn referenced_non_key_column_is_not_forced_unique() {
        // Issue #136: only a real PK/unique key must stay unique. `dict.code`
        // is referenced but is neither pk nor a recorded unique column, so a
        // single-level dictionary must generate duplicates instead of
        // failing the categorical precheck.
        let mut columns = HashMap::new();
        columns.insert(
            "code".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["X".to_string()],
                    weights: vec![1.0],
                }),
                ..Default::default()
            },
        );
        let dict = TableModel {
            version: 1,
            table: "dict".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            unique_columns: Vec::new(),
            columns,
            copula: CopulaInfo {
                column_order: vec!["code".to_string()],
                correlation: vec![vec![1.0]],
            },
            fk_cardinality: Default::default(),
        };
        let mut models = HashMap::new();
        models.insert("dict".to_string(), dict);
        models.insert("item".to_string(), int_key_model("item", "code", 0.0));

        let mut dict_rule = single_rule("dict", vec![]);
        dict_rule.rows = Some(5);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![dict_rule, references_rule("item", "code", "dict.code")],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default())
            .expect("non-key referenced column must not be forced unique");
        let codes: Vec<String> = result.tables["dict"]
            .iter()
            .map(|row| row[0].to_string())
            .collect();
        assert_eq!(codes, vec!["\"X\""; 5]);
    }

    #[test]
    fn referenced_unique_index_column_is_forced_unique() {
        // The same column is enforced when the model records it as a
        // single-column unique index even though it is not the pk.
        let mut model = int_range_model("dict", "code", 1.0, 3.0);
        model.pk = vec![];
        model.unique_columns = vec!["code".to_string()];
        let mut models = HashMap::new();
        models.insert("dict".to_string(), model);
        models.insert("item".to_string(), int_key_model("item", "code", 0.0));

        let mut dict_rule = single_rule("dict", vec![]);
        dict_rule.rows = Some(10);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![dict_rule, references_rule("item", "code", "dict.code")],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("unique-index referenced column must stay unique");
        assert!(err.contains("dict.code"), "error: {err}");
        assert!(err.contains("at most 3"), "error: {err}");
    }

    #[test]
    fn referenced_key_grid_fill_covers_min_max_range() {
        // Issue #136: an integer key whose marginal concentrates on a few
        // values must fill the surplus from the whole [min, max] grid, not
        // fail after 10k redraws. min=1, max=10 → exactly 10 unique values.
        let mut models = HashMap::new();
        models.insert(
            "parent".to_string(),
            int_range_model("parent", "id", 1.0, 10.0),
        );
        models.insert("child".to_string(), int_key_model("child", "id", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(10);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, references_rule("child", "id", "parent.id")],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default())
            .expect("grid fill must cover the requested unique keys");
        let ids: Vec<i64> = result.tables["parent"]
            .iter()
            .map(|row| row[0].as_i64().unwrap())
            .collect();
        assert_eq!(ids.len(), 10);
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 10, "parent ids must be unique: {ids:?}");
        assert!(
            ids.iter().all(|id| (1..=10).contains(id)),
            "filled keys must stay inside [min, max]: {ids:?}"
        );
    }

    #[test]
    fn referenced_key_capacity_is_checked_before_redraws() {
        // min=1, max=3 → at most 3 unique integer keys; requesting 10 rows
        // must fail fast with the capacity, not after 10k redraws.
        let mut models = HashMap::new();
        models.insert(
            "parent".to_string(),
            int_range_model("parent", "id", 1.0, 3.0),
        );
        models.insert("child".to_string(), int_key_model("child", "id", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(10);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, references_rule("child", "id", "parent.id")],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("capacity below row count must error");
        assert!(err.contains("parent.id"), "error: {err}");
        assert!(err.contains("at most 3"), "error: {err}");
        assert!(err.contains("10 rows"), "error: {err}");
        assert!(
            !err.contains("redraws"),
            "precheck must fire before the redraw budget: {err}"
        );
    }

    #[test]
    fn child_fk_values_come_from_parent_column() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        // orders 模型含全部列（与真实训练产物一致）：total + FK 列 user_id
        let mut order_columns = HashMap::new();
        order_columns.insert(
            "total".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 10.0,
                    scale: 2.0,
                }),
                ..Default::default()
            },
        );
        order_columns.insert(
            "user_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        models.insert(
            "orders".to_string(),
            TableModel {
                version: 1,
                table: "orders".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: order_columns,
                copula: CopulaInfo {
                    column_order: vec!["total".to_string(), "user_id".to_string()],
                    correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "user_id".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: false },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
                single_rule("users", vec![]),
            ],
        };

        let config = config(&["users", "orders"], 30);

        let result = generate(&models, &rules, &config).unwrap();

        let users = result.tables.get("users").unwrap();
        let orders = result.tables.get("orders").unwrap();
        assert_eq!(users.len(), 30);
        assert_eq!(orders.len(), 30);

        let parent_ids: std::collections::HashSet<u64> = users
            .iter()
            .filter_map(|r| r.first())
            .filter_map(|v| v.as_f64())
            .map(|f| f.to_bits())
            .collect();
        assert!(!parent_ids.is_empty());

        let user_id_idx = 1;
        for row in orders {
            let f = row[user_id_idx].as_f64().expect("FK must stay numeric");
            assert!(
                parent_ids.contains(&f.to_bits()),
                "FK value {} not in parent ids",
                f
            );
        }
    }

    #[test]
    fn should_generate_three_table_chain_with_referential_integrity() {
        fn chain_model(table: &str, columns: &[&str]) -> TableModel {
            let modeled_columns = columns
                .iter()
                .map(|column| {
                    (
                        (*column).to_string(),
                        ColumnModel {
                            logical_type: LogicalType::Numerical,
                            rounding: Some(0),
                            datetime_epoch: None,
                            decimal_scale: None,
                            datetime_format: None,
                            marginal: Marginal::Normal(NormalParams {
                                loc: 100.0,
                                scale: 15.0,
                            }),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            let dimension = columns.len();
            TableModel {
                version: 1,
                table: table.to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec!["id".to_string()],
                columns: modeled_columns,
                copula: CopulaInfo {
                    column_order: columns.iter().map(|column| (*column).to_string()).collect(),
                    correlation: (0..dimension)
                        .map(|i| {
                            (0..dimension)
                                .map(|j| if i == j { 1.0 } else { 0.0 })
                                .collect()
                        })
                        .collect(),
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let models = HashMap::from([
            ("a".to_string(), chain_model("a", &["id"])),
            ("b".to_string(), chain_model("b", &["id", "parent"])),
            ("c".to_string(), chain_model("c", &["id", "parent"])),
        ]);
        let relationship = |parent: &str| Relationship {
            pk: "parent".to_string(),
            references: vec![format!("{}.id", parent)],
            pool_strategy: PoolStrategy::Projection { unique: false },
            null_label: "null".to_string(),
            cardinality: Default::default(),
            derive: Vec::new(),
        };
        let mut a = single_rule("a", vec![]);
        a.rows = Some(3);
        let mut b = single_rule("b", vec![relationship("a")]);
        b.rows = Some(10);
        let mut c = single_rule("c", vec![relationship("b")]);
        c.rows = Some(20);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![c, b, a],
        };

        let result = generate(&models, &rules, &GeneratorConfig::default()).unwrap();
        let a_rows = result.tables.get("a").unwrap();
        let b_rows = result.tables.get("b").unwrap();
        let c_rows = result.tables.get("c").unwrap();
        let a_ids: std::collections::HashSet<i64> =
            a_rows.iter().filter_map(|row| row[0].as_i64()).collect();
        let b_ids: std::collections::HashSet<i64> =
            b_rows.iter().filter_map(|row| row[0].as_i64()).collect();

        assert_eq!(a_rows.len(), 3);
        assert_eq!(b_rows.len(), 10);
        assert_eq!(c_rows.len(), 20);
        assert!(b_rows.iter().all(|row| row[1]
            .as_i64()
            .map(|id| a_ids.contains(&id))
            .unwrap_or(false)));
        assert!(c_rows.iter().all(|row| row[1]
            .as_i64()
            .map(|id| b_ids.contains(&id))
            .unwrap_or(false)));
    }

    #[test]
    fn generate_errors_when_reference_target_missing() {
        let mut models = HashMap::new();
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 10.0, 2.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule(
                "orders",
                vec![Relationship {
                    pk: "total".to_string(),
                    references: vec!["ghost.id".to_string()],
                    pool_strategy: PoolStrategy::Projection { unique: false },
                    null_label: "null".to_string(),
                    cardinality: Default::default(),
                    derive: Vec::new(),
                }],
            )],
        };

        let config = config(&["orders"], 5);
        let err = generate(&models, &rules, &config).unwrap_err();
        assert!(
            err.contains("ghost.id"),
            "error should name the target: {}",
            err
        );
    }

    #[test]
    fn should_weight_fk_references_by_parent_frequency() {
        fn cat_model(table: &str, column: &str, values: &[&str], weights: &[f64]) -> TableModel {
            let mut columns = HashMap::new();
            columns.insert(
                column.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Categorical,
                    rounding: None,
                    datetime_epoch: None,
                    decimal_scale: None,
                    datetime_format: None,
                    marginal: Marginal::Categorical(CategoricalParams {
                        values: values.iter().map(|s| s.to_string()).collect(),
                        weights: weights.to_vec(),
                    }),
                    ..Default::default()
                },
            );
            TableModel {
                version: 1,
                table: table.to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![column.to_string()],
                columns,
                copula: CopulaInfo {
                    column_order: vec![column.to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            cat_model("users", "id", &["a", "b", "c"], &[0.6, 0.3, 0.1]),
        );
        models.insert(
            "orders".to_string(),
            cat_model("orders", "user_id", &["a", "b", "c"], &[0.6, 0.3, 0.1]),
        );

        let mut users = single_rule("users", vec![]);
        users.rows = Some(3);
        let orders = TableRule {
            name: "orders".to_string(),
            columns: HashMap::new(),
            derive: vec![],
            branches: vec![],
            rows: Some(10_000),
            relationships: vec![Relationship {
                pk: "user_id".to_string(),
                references: vec!["users.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
            strategy: TableStrategy::Weighted,
        };
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![users, orders],
        };

        let cfg = GeneratorConfig {
            seed: Some(42),
            ..GeneratorConfig::default()
        };
        let result = generate(&models, &rules, &cfg).expect("Weighted must not error");
        let child = result.tables.get("orders").unwrap();
        assert_eq!(child.len(), 10_000);

        let mut counts = HashMap::new();
        for row in child {
            let key = row[0].as_str().expect("fk string").to_string();
            *counts.entry(key).or_insert(0) += 1;
        }
        let share = |k: &str| *counts.get(k).unwrap_or(&0) as f64 / 10_000.0;
        assert!(
            (share("a") - 0.6).abs() < 0.05,
            "a share {} not within 5pp of 0.6",
            share("a")
        );
        assert!(
            (share("b") - 0.3).abs() < 0.05,
            "b share {} not within 5pp of 0.3",
            share("b")
        );
        assert!(
            (share("c") - 0.1).abs() < 0.05,
            "c share {} not within 5pp of 0.1",
            share("c")
        );
    }

    #[test]
    fn fixed_pool_strategy_uses_yaml_values() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule(
                "users",
                vec![Relationship {
                    pk: "id".to_string(),
                    references: vec!["region.code".to_string()],
                    pool_strategy: PoolStrategy::Fixed {
                        values: vec!["CN".to_string(), "US".to_string()],
                    },
                    null_label: "null".to_string(),
                    cardinality: Default::default(),
                    derive: Vec::new(),
                }],
            )],
        };

        let config = config(&["users"], 10);
        let result = generate(&models, &rules, &config).unwrap();
        let users = result.tables.get("users").unwrap();
        assert_eq!(users.len(), 10);
        for row in users {
            let v = row.last().unwrap();
            if let Some(s) = v.as_str() {
                assert!(s == "CN" || s == "US", "unexpected FK value: {}", s);
            }
        }
    }

    #[test]
    fn categorical_column_generates_declared_values() {
        let mut columns = HashMap::new();
        columns.insert(
            "status".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["open".to_string(), "closed".to_string()],
                    weights: vec![0.5, 0.5],
                }),
                ..Default::default()
            },
        );
        let mut models = HashMap::new();
        models.insert(
            "tasks".to_string(),
            TableModel {
                version: 1,
                table: "tasks".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns,
                copula: CopulaInfo {
                    column_order: vec!["status".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("tasks", vec![])],
        };

        let config = config(&["tasks"], 20);
        let result = generate(&models, &rules, &config).unwrap();
        for row in result.tables.get("tasks").unwrap() {
            let v = row.first().unwrap();
            let s = v.as_str().expect("categorical value must be a string");
            assert!(s == "open" || s == "closed", "unexpected: {}", s);
        }
    }

    #[test]
    fn should_generate_on_grid_values_for_discrete_numeric() {
        let levels: Vec<String> = (1..=19).map(|level| level.to_string()).collect();
        let mut models = HashMap::new();
        models.insert(
            "payments".to_string(),
            TableModel {
                version: 1,
                table: "payments".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: HashMap::from([(
                    "amount".to_string(),
                    ColumnModel {
                        logical_type: LogicalType::Numerical,
                        rounding: Some(0),
                        datetime_epoch: None,
                        decimal_scale: None,
                        datetime_format: None,
                        min: Some(1.0),
                        max: Some(19.0),
                        null_rate: None,
                        marginal: Marginal::Categorical(CategoricalParams {
                            values: levels.clone(),
                            weights: vec![1.0 / 19.0; 19],
                        }),
                        pii: None,
                        pii_phone_style: None,
                    },
                )]),
                copula: CopulaInfo {
                    column_order: vec!["amount".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("payments", vec![])],
        };

        let result = generate(&models, &rules, &config(&["payments"], 1000)).unwrap();
        let rows = result.tables.get("payments").unwrap();

        assert_eq!(rows.len(), 1000);
        assert!(rows.iter().all(|row| row[0].is_number()));
        assert!(rows.iter().all(|row| {
            row[0]
                .as_i64()
                .map(|value| (1..=19).contains(&value))
                .unwrap_or(false)
        }));
    }

    #[test]
    fn zipf_strategy_generates_all_rows() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![TableRule {
                name: "users".to_string(),
                columns: HashMap::new(),
                derive: vec![],
                branches: vec![],
                rows: None,
                relationships: vec![],
                strategy: TableStrategy::Zipf,
            }],
        };

        let config = config(&["users"], 25);
        let result = generate(&models, &rules, &config).unwrap();
        assert_eq!(result.tables.get("users").unwrap().len(), 25);
    }

    #[test]
    fn unique_fk_never_repeats() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 10.0, 2.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "total".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: true },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
                single_rule("users", vec![]),
            ],
        };

        let config = config(&["users", "orders"], 5);
        let result = generate(&models, &rules, &config).unwrap();

        let users = result.tables.get("users").unwrap();
        let orders = result.tables.get("orders").unwrap();
        assert_eq!(users.len(), 5);
        assert_eq!(orders.len(), 5);

        let parent_ids: std::collections::HashSet<u64> = users
            .iter()
            .filter_map(|r| r.first())
            .filter_map(|v| v.as_f64())
            .map(|f| f.to_bits())
            .collect();

        let mut fk_seen = std::collections::HashSet::new();
        for row in orders {
            let f = row[0].as_f64().expect("FK must stay numeric");
            assert!(parent_ids.contains(&f.to_bits()));
            assert!(fk_seen.insert(f.to_bits()), "unique FK repeated: {}", f);
        }
    }

    #[test]
    fn referenced_continuous_column_preflight_names_capacity_and_remedies() {
        // 已知限制 #5 修复：连续边际的 referenced 列在进入 10000 次重抽前，
        // 预检就应报出父列的观测唯一值容量与三条解法提示。
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 10.0, 2.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "total".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: true },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
                single_rule("users", vec![]),
            ],
        };

        let mut config = config(&["orders"], 300);
        config.rows_per_table.insert("users".to_string(), 5);

        let err = generate(&models, &rules, &config).unwrap_err();
        assert!(
            err.contains("5 distinct value(s)"),
            "error should state the observed parent capacity: {}",
            err
        );
        assert!(
            err.contains("--sample") && err.contains("unique: false") && err.contains("values"),
            "error should list the remedies: {}",
            err
        );
    }

    #[test]
    fn unique_fk_errors_when_child_exceeds_parent_pool() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 10.0, 2.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "total".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: true },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
                single_rule("users", vec![]),
            ],
        };

        let mut config = config(&["orders"], 5);
        config.rows_per_table.insert("users".to_string(), 3);

        let err = generate(&models, &rules, &config).unwrap_err();
        assert!(err.contains("unique FK"), "error: {}", err);
        assert!(
            err.contains("'total'"),
            "error should name the column: {}",
            err
        );
        // Known-limitation #5: the preflight states the generated pool size,
        // the parent column's observed capacity, and the remedies.
        assert!(err.contains("3 generated value(s)"), "error: {}", err);
        assert!(
            err.contains("observed 5 distinct value(s) at train time"),
            "error should distinguish observed capacity: {}",
            err
        );
        assert!(
            err.contains("unique: false") && err.contains("values pool"),
            "error should list remedies: {}",
            err
        );
    }

    #[test]
    fn unique_fk_with_zipf_is_rejected() {
        // Behaviour change (#65c): unique + zipf is now supported via
        // Efraimidis–Spirakis sampling without replacement.
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 5.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                TableRule {
                    name: "orders".to_string(),
                    columns: HashMap::new(),
                    derive: vec![],
                    branches: vec![],
                    rows: None,
                    relationships: vec![Relationship {
                        pk: "total".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: true },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                    strategy: TableStrategy::Zipf,
                },
                single_rule("users", vec![]),
            ],
        };

        let config = config(&["users", "orders"], 5);
        let result = generate(&models, &rules, &config).expect("unique+zipf must not error");
        let orders = result.tables.get("orders").unwrap();
        let mut seen = std::collections::HashSet::new();
        for row in orders {
            let bits = row[0].as_f64().expect("numeric fk").to_bits();
            assert!(seen.insert(bits), "unique+zipf repeated a parent key");
        }
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn same_seed_yields_different_streams_per_table() {
        let mut models = HashMap::new();
        models.insert("alpha".to_string(), numerical_model("alpha", "v", 0.0, 1.0));
        models.insert("beta".to_string(), numerical_model("beta", "v", 0.0, 1.0));

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("alpha", vec![]), single_rule("beta", vec![])],
        };

        let config = config(&["alpha", "beta"], 8);
        let result = generate(&models, &rules, &config).unwrap();

        let a = &result.tables.get("alpha").unwrap()[0][0];
        let b = &result.tables.get("beta").unwrap()[0][0];
        assert_ne!(
            a, b,
            "tables must not share one Gaussian stream under the same --seed"
        );
    }

    #[test]
    fn integer_column_generates_whole_numbers() {
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 100.0,
                    scale: 15.0,
                }),
                ..Default::default()
            },
        );
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            TableModel {
                version: 1,
                table: "users".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns,
                copula: CopulaInfo {
                    column_order: vec!["id".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("users", vec![])],
        };

        let config = config(&["users"], 30);
        let result = generate(&models, &rules, &config).unwrap();
        for row in result.tables.get("users").unwrap() {
            let v = row.first().unwrap();
            let f = v
                .as_i64()
                .expect("integer column must emit integral values");
            assert_eq!(f as f64, f as f64);
        }
    }

    #[test]
    fn fk_copies_preserve_parent_integer_type() {
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 100.0,
                    scale: 15.0,
                }),
                ..Default::default()
            },
        );
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            TableModel {
                version: 1,
                table: "users".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns,
                copula: CopulaInfo {
                    column_order: vec!["id".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );
        models.insert(
            "orders".to_string(),
            numerical_model("orders", "total", 5.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "total".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: true },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
                single_rule("users", vec![]),
            ],
        };

        let config = config(&["users", "orders"], 4);
        let result = generate(&models, &rules, &config).unwrap();
        for row in result.tables.get("orders").unwrap() {
            assert!(
                row[0].is_i64() || row[0].is_u64(),
                "FK copy must stay integer, got {}",
                row[0]
            );
        }
    }

    #[test]
    fn clipping_enforces_min_max_bounds() {
        let mut models = HashMap::new();
        models.insert(
            "metrics".to_string(),
            TableModel {
                version: 1,
                table: "metrics".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: HashMap::from([(
                    "value".to_string(),
                    ColumnModel {
                        logical_type: LogicalType::Numerical,
                        rounding: None,
                        datetime_epoch: None,
                        decimal_scale: None,
                        datetime_format: None,
                        min: Some(0.0),
                        max: Some(120.0),
                        null_rate: None,
                        marginal: Marginal::Normal(NormalParams {
                            loc: 100.0,
                            scale: 50.0,
                        }),
                        pii: None,
                        pii_phone_style: None,
                    },
                )]),
                copula: CopulaInfo {
                    column_order: vec!["value".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("metrics", vec![])],
        };

        let mut config = config(&["metrics"], 200);
        config.enforce_min_max_values = true;
        let result = generate(&models, &rules, &config).unwrap();
        for row in result.tables.get("metrics").unwrap() {
            let v = row[0].as_f64().unwrap();
            assert!(
                (0.0..=120.0).contains(&v),
                "clipped value {} out of [0, 120]",
                v
            );
        }
    }

    #[test]
    fn clipping_disabled_allows_out_of_range_values() {
        let mut models = HashMap::new();
        models.insert(
            "metrics".to_string(),
            TableModel {
                version: 1,
                table: "metrics".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: HashMap::from([(
                    "value".to_string(),
                    ColumnModel {
                        logical_type: LogicalType::Numerical,
                        rounding: None,
                        datetime_epoch: None,
                        decimal_scale: None,
                        datetime_format: None,
                        min: Some(0.0),
                        max: Some(101.0),
                        null_rate: None,
                        marginal: Marginal::Normal(NormalParams {
                            loc: 100.0,
                            scale: 50.0,
                        }),
                        pii: None,
                        pii_phone_style: None,
                    },
                )]),
                copula: CopulaInfo {
                    column_order: vec!["value".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("metrics", vec![])],
        };

        let mut config = config(&["metrics"], 200);
        config.enforce_min_max_values = false;
        let result = generate(&models, &rules, &config).unwrap();
        let any_over = result
            .tables
            .get("metrics")
            .unwrap()
            .iter()
            .any(|row| row[0].as_f64().unwrap() > 101.0);
        assert!(any_over, "with clipping disabled the tail must exceed max");
    }

    #[test]
    fn generated_data_carries_column_names() {
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("users", vec![])],
        };

        let config = config(&["users"], 3);
        let result = generate(&models, &rules, &config).unwrap();
        assert_eq!(result.columns.get("users"), Some(&vec!["id".to_string()]));
    }

    fn zero_null_rate_snapshot() -> GeneratedData {
        // Two tables, mixed None/Some(0.0) null_rate, FK sampling + copula.
        // Captured before null-injection landed so AC2 can lock byte identity.
        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let mut order_columns = HashMap::new();
        order_columns.insert(
            "amount".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc: 10.0,
                    scale: 2.0,
                }),
                ..Default::default()
            },
        );
        order_columns.insert(
            "user_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        models.insert(
            "orders".to_string(),
            TableModel {
                version: 1,
                table: "orders".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: order_columns,
                copula: CopulaInfo {
                    column_order: vec!["amount".to_string(), "user_id".to_string()],
                    correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule("users", vec![]),
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "user_id".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: false },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
            ],
        };

        generate(&models, &rules, &config(&["users", "orders"], 4)).unwrap()
    }

    #[test]
    fn should_keep_zero_null_rate_output_byte_identical() {
        let result = zero_null_rate_snapshot();
        let users = serde_json::to_string(result.tables.get("users").unwrap()).unwrap();
        let orders = serde_json::to_string(result.tables.get("orders").unwrap()).unwrap();
        // Captured from this test on the pre-null-injection generator
        // (seed 42, 4 rows, mixed None/Some(0.0) null_rate, FK + copula).
        assert_eq!(
            users,
            "[[2.3076754763602025],[-0.5264344435639146],[-0.48212996526018514],[-0.07395728769978405]]"
        );
        assert_eq!(
            orders,
            "[[8.56627954969241,-0.48212996526018514],[9.248506620196224,-0.48212996526018514],[8.233932622046893,2.3076754763602025],[7.009810102099152,-0.07395728769978405]]"
        );
    }

    /// Guards the schema extension in
    /// `docs/plans/2026-09-15-synth-rules-v1-extension.md`: rules loaded from a
    /// real YAML file (not a Rust struct) must keep producing byte-identical
    /// output. Values captured from this test before the schema extension.
    #[test]
    fn should_keep_legacy_rules_yaml_output_byte_identical() {
        let yaml = r#"
version: "1"
tables:
  - name: users
    rows: 4
    relationships: []
  - name: orders
    rows: 4
    columns:
      user_id:
        null_rate: 0.25
      amount:
        null_rate: 0.0
    relationships:
      - pk: user_id
        references: [users.id]
        pool_strategy: !projection
          unique: false
    strategy: zipf
"#;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rules.yaml");
        std::fs::write(&path, yaml).expect("write rules");
        let rules = SynthRules::load(&path).expect("load rules");
        rules.validate().expect("validate rules");

        let mut models = HashMap::new();
        models.insert(
            "users".to_string(),
            numerical_model("users", "id", 0.0, 1.0),
        );

        let mut order_columns = HashMap::new();
        order_columns.insert(
            "amount".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                null_rate: None,
                marginal: Marginal::Normal(NormalParams {
                    loc: 10.0,
                    scale: 2.0,
                }),
                ..Default::default()
            },
        );
        order_columns.insert(
            "user_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        models.insert(
            "orders".to_string(),
            TableModel {
                version: 1,
                table: "orders".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns: order_columns,
                copula: CopulaInfo {
                    column_order: vec!["amount".to_string(), "user_id".to_string()],
                    correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            },
        );

        let data = generate(&models, &rules, &config(&["users", "orders"], 4)).unwrap();
        let users = serde_json::to_string(data.tables.get("users").unwrap()).unwrap();
        let orders = serde_json::to_string(data.tables.get("orders").unwrap()).unwrap();
        // Captured from this test on the pre-extension generator (seed 42, 4
        // rows, FK projection pool, rules-driven `null_rate` on the FK column
        // and `strategy: zipf`). Any schema change that perturbs these numbers
        // for a legacy rules file must be justified in the PR.
        assert_eq!(users, "[[2.3076754763602025],[-0.5264344435639146],[-0.48212996526018514],[-0.07395728769978405]]");
        assert_eq!(orders, "[[8.56627954969241,null],[9.248506620196224,-0.5264344435639146],[8.233932622046893,null],[7.009810102099152,-0.5264344435639146]]");
    }

    fn model_with_null_rate(table: &str, column: &str, null_rate: f64) -> TableModel {
        let mut model = numerical_model(table, column, 0.0, 1.0);
        model.columns.get_mut(column).unwrap().null_rate = Some(null_rate);
        model
    }

    #[test]
    fn should_reproduce_training_null_rate() {
        let models = HashMap::from([(
            "users".to_string(),
            model_with_null_rate("users", "email", 0.20),
        )]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("users", vec![])],
        };

        let result = generate(&models, &rules, &config(&["users"], 10_000)).unwrap();
        let rows = result.tables.get("users").unwrap();
        assert_eq!(rows.len(), 10_000);
        let nulls = rows.iter().filter(|row| row[0].is_null()).count();
        let observed = nulls as f64 / rows.len() as f64;
        assert!(
            (0.17..=0.23).contains(&observed),
            "observed null rate {observed} outside [0.17, 0.23] ({nulls}/10000)"
        );
    }

    #[test]
    fn should_place_nulls_identically_for_same_seed() {
        let models = HashMap::from([(
            "users".to_string(),
            model_with_null_rate("users", "email", 0.20),
        )]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("users", vec![])],
        };
        let cfg = config(&["users"], 200);

        let first = generate(&models, &rules, &cfg).unwrap();
        let second = generate(&models, &rules, &cfg).unwrap();
        let mask = |data: &GeneratedData| -> Vec<bool> {
            data.tables["users"]
                .iter()
                .map(|row| row[0].is_null())
                .collect()
        };
        let first_mask = mask(&first);
        let second_mask = mask(&second);
        assert_eq!(first_mask, second_mask);
        assert!(
            first_mask.iter().any(|is_null| *is_null),
            "same-seed match must include real NULLs, not an all-filled column"
        );
        assert!(
            first_mask.iter().any(|is_null| !*is_null),
            "same-seed match must include real values, not an all-NULL column"
        );
    }

    #[test]
    fn should_keep_fk_values_in_parent_pool_when_null_rate_is_set() {
        let parent = model_with_null_rate("users", "id", 0.5);

        let mut child_columns = HashMap::new();
        child_columns.insert(
            "user_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                null_rate: Some(0.1),
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        let child = TableModel {
            version: 1,
            table: "orders".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns: child_columns,
            copula: CopulaInfo {
                column_order: vec!["user_id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };

        let models = HashMap::from([("users".to_string(), parent), ("orders".to_string(), child)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![
                single_rule("users", vec![]),
                single_rule(
                    "orders",
                    vec![Relationship {
                        pk: "user_id".to_string(),
                        references: vec!["users.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: false },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
            ],
        };

        let result = generate(&models, &rules, &config(&["users", "orders"], 200)).unwrap();
        let parent_rows = result.tables.get("users").unwrap();
        assert!(
            parent_rows.iter().all(|row| !row[0].is_null()),
            "referenced parent key must never be NULL"
        );
        let pool: std::collections::HashSet<String> =
            parent_rows.iter().map(|row| row[0].to_string()).collect();

        let child_rows = result.tables.get("orders").unwrap();
        let mut saw_null = false;
        let mut saw_member = false;
        for row in child_rows {
            if row[0].is_null() {
                saw_null = true;
                continue;
            }
            assert!(
                pool.contains(&row[0].to_string()),
                "FK value {} is neither NULL nor in the parent pool",
                row[0]
            );
            saw_member = true;
        }
        assert!(
            saw_null,
            "FK column with null_rate 0.1 must emit some NULLs"
        );
        assert!(saw_member, "FK column must still draw some parent keys");
    }

    #[test]
    fn should_override_null_rate_from_rules() {
        let models = HashMap::from([(
            "users".to_string(),
            model_with_null_rate("users", "email", 0.50),
        )]);
        let mut forced_zero = single_rule("users", vec![]);
        forced_zero.columns.insert(
            "email".to_string(),
            ColumnRule {
                null_rate: Some(0.0),
                marginal: None,
                ..Default::default()
            },
        );
        let zero_rules = SynthRules {
            version: "1".to_string(),
            tables: vec![forced_zero],
        };
        let zero_result = generate(&models, &zero_rules, &config(&["users"], 200)).unwrap();
        assert!(
            zero_result.tables["users"]
                .iter()
                .all(|row| !row[0].is_null()),
            "rules null_rate 0.0 must suppress the model's 0.50 rate"
        );

        let mut forced_rate = single_rule("users", vec![]);
        forced_rate.columns.insert(
            "email".to_string(),
            ColumnRule {
                null_rate: Some(0.20),
                marginal: None,
                ..Default::default()
            },
        );
        let mut zero_model = model_with_null_rate("users", "email", 0.0);
        zero_model.columns.get_mut("email").unwrap().null_rate = Some(0.0);
        let models = HashMap::from([("users".to_string(), zero_model)]);
        let rate_rules = SynthRules {
            version: "1".to_string(),
            tables: vec![forced_rate],
        };
        let rate_result = generate(&models, &rate_rules, &config(&["users"], 10_000)).unwrap();
        let nulls = rate_result.tables["users"]
            .iter()
            .filter(|row| row[0].is_null())
            .count();
        let observed = nulls as f64 / 10_000.0;
        assert!(
            (0.17..=0.23).contains(&observed),
            "rules null_rate 0.20 must win over model 0.0, got {observed}"
        );
    }

    #[test]
    fn should_not_consume_unique_fk_pool_on_null_rows() {
        let parent = numerical_model("users", "id", 0.0, 1.0);
        let mut child_columns = HashMap::new();
        child_columns.insert(
            "user_id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                null_rate: Some(0.5),
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        let child = TableModel {
            version: 1,
            table: "orders".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns: child_columns,
            copula: CopulaInfo {
                column_order: vec!["user_id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("users".to_string(), parent), ("orders".to_string(), child)]);
        let mut parent_rule = single_rule("users", vec![]);
        parent_rule.rows = Some(10);
        let mut child_rule = single_rule(
            "orders",
            vec![Relationship {
                pk: "user_id".to_string(),
                references: vec!["users.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: true },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        child_rule.rows = Some(14);
        child_rule.columns.insert(
            "user_id".to_string(),
            ColumnRule {
                null_rate: Some(0.5),
                marginal: None,
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        // The seed is pinned so the draw cannot decide the outcome. This fixture
        // only means something while the child has more rows (14) than the
        // parent pool (10): if NULL rows consumed the pool, 14 draws would
        // exhaust 10 slots and `generate` would error. Unseeded, the non-NULL
        // count lands above 10 in roughly 3% of runs, which made the suite (and
        // CI) fail at random. Seed 42 draws 8 non-NULL rows, so the scenario
        // still exercises the same path.
        let result = generate(
            &models,
            &rules,
            &GeneratorConfig {
                seed: Some(42),
                ..Default::default()
            },
        )
        .expect("NULL unique-FK rows must not exhaust the parent pool");
        let pool: std::collections::HashSet<String> = result.tables["users"]
            .iter()
            .map(|row| row[0].to_string())
            .collect();
        let mut used = std::collections::HashSet::new();
        for row in &result.tables["orders"] {
            if row[0].is_null() {
                continue;
            }
            let key = row[0].to_string();
            assert!(pool.contains(&key));
            assert!(used.insert(key), "non-null unique FK must not repeat");
        }
        assert!(
            result.tables["orders"].iter().any(|row| row[0].is_null()),
            "expected some NULL FK rows so the extra children can fit"
        );
    }

    fn legacy_unquantized_amt_json() -> String {
        let mut columns = HashMap::new();
        columns.insert(
            "amt".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                min: Some(1.0),
                max: Some(2000.0),
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc: 1004.5678,
                    scale: 12.5,
                }),
                pii: None,
                pii_phone_style: None,
            },
        );
        let model = TableModel {
            version: 1,
            table: "payments".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "native".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["amt".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("payments".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("payments", vec![])],
        };
        let result = generate(&models, &rules, &config(&["payments"], 8)).unwrap();
        serde_json::to_string(result.tables.get("payments").unwrap()).expect("serialize rows")
    }

    #[test]
    fn should_keep_legacy_model_without_decimal_scale_byte_identical() {
        // Captured from current generator output (decimal_scale: None, seed 42,
        // 8 rows) BEFORE quantization landed. A regression that starts
        // quantizing legacy models will change this JSON.
        const EXPECTED: &str = "[[1007.664388321776],[1021.4910250901899],[1000.258291072789],[1022.4674214957709],[989.8366471906627],[1004.3359119647007],[1007.8413059613897],[982.1004635402403]]";
        assert_eq!(legacy_unquantized_amt_json(), EXPECTED);
    }

    fn scaled_amt_model(decimal_scale: u8, loc: f64, std_dev: f64) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            "amt".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: Some(decimal_scale),
                datetime_format: None,
                min: Some(1.0),
                max: Some(9999.0),
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc,
                    scale: std_dev,
                }),
                pii: None,
                pii_phone_style: None,
            },
        );
        TableModel {
            version: 1,
            table: "payments".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "native".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["amt".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    fn matches_scaled_decimal(s: &str, max_frac: usize) -> bool {
        let Some((int_part, frac)) = s.split_once('.') else {
            return false;
        };
        !int_part.is_empty()
            && int_part.bytes().all(|b| b.is_ascii_digit())
            && (1..=max_frac).contains(&frac.len())
            && frac.bytes().all(|b| b.is_ascii_digit())
    }

    fn generated_amt_strings(decimal_scale: u8, rows: usize) -> Vec<String> {
        let models = HashMap::from([(
            "payments".to_string(),
            scaled_amt_model(decimal_scale, 1004.5678, 50.0),
        )]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("payments", vec![])],
        };
        let result = generate(&models, &rules, &config(&["payments"], rows)).unwrap();
        result
            .tables
            .get("payments")
            .unwrap()
            .iter()
            .map(|row| match &row[0] {
                Value::Number(n) => n.to_string(),
                other => panic!("expected number, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn quantize_is_bit_exact_and_uses_decimal_half_up() {
        assert_eq!(quantize(1.23456, 4).to_bits(), 1.2346f64.to_bits());
        assert_eq!(quantize(1.23455, 4).to_bits(), 1.2346f64.to_bits());
        assert_eq!(quantize(1.23454, 4).to_bits(), 1.2345f64.to_bits());
        assert_eq!(quantize(1.225, 2).to_bits(), 1.23f64.to_bits());
        assert_eq!(quantize(-1.225, 2).to_bits(), (-1.23f64).to_bits());
        let artefact = quantize(1004.9999999999999, 4);
        assert_eq!(artefact.to_bits(), 1005.0f64.to_bits());
        assert!(!format!("{artefact}").contains("9999999"));
    }

    #[test]
    fn should_quantize_generated_values_to_four_place_scale() {
        for s in generated_amt_strings(4, 10_000) {
            assert!(
                matches_scaled_decimal(&s, 4),
                "value {s} must match ^\\d+\\.\\d{{1,4}}$"
            );
            assert!(!s.contains("9999999"), "trailing 9s artefact: {s}");
        }
    }

    #[test]
    fn should_quantize_generated_values_to_two_place_scale() {
        for s in generated_amt_strings(2, 10_000) {
            assert!(
                matches_scaled_decimal(&s, 2),
                "value {s} must match ^\\d+\\.\\d{{1,2}}$"
            );
            assert!(!s.contains("9999999"), "trailing 9s artefact: {s}");
        }
    }

    #[test]
    fn should_keep_integer_columns_emitting_i64() {
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                datetime_epoch: None,
                decimal_scale: Some(0),
                datetime_format: None,
                min: Some(0.0),
                max: Some(100.0),
                null_rate: Some(0.0),
                marginal: Marginal::Normal(NormalParams {
                    loc: 50.0,
                    scale: 10.0,
                }),
                pii: None,
                pii_phone_style: None,
            },
        );
        let model = TableModel {
            version: 1,
            table: "ids".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "native".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["id".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["id".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("ids".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("ids", vec![])],
        };
        let result = generate(&models, &rules, &config(&["ids"], 200)).unwrap();
        for row in result.tables.get("ids").unwrap() {
            assert!(
                row[0].as_i64().is_some(),
                "rounding Some(0) must emit Value::Number(i64), got {:?}",
                row[0]
            );
        }
    }

    #[test]
    fn should_keep_legacy_datetime_model_behaviour() {
        fn datetime_categorical(logical_type: LogicalType) -> TableModel {
            let mut columns = HashMap::new();
            columns.insert(
                "created_at".to_string(),
                ColumnModel {
                    logical_type,
                    rounding: None,
                    datetime_epoch: None,
                    decimal_scale: None,
                    datetime_format: None,
                    min: None,
                    max: None,
                    null_rate: None,
                    marginal: Marginal::Categorical(CategoricalParams {
                        values: vec!["2024-01-01".into(), "2024-06-01".into()],
                        weights: vec![0.5, 0.5],
                    }),
                    pii: None,
                    pii_phone_style: None,
                },
            );
            TableModel {
                version: 1,
                table: "t".to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![],
                columns,
                copula: CopulaInfo {
                    column_order: vec!["created_at".to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let legacy = datetime_categorical(LogicalType::Datetime);
        let as_cat = datetime_categorical(LogicalType::Categorical);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let cfg = config(&["t"], 80);
        let mut models_dt = HashMap::new();
        models_dt.insert("t".to_string(), legacy);
        let mut models_cat = HashMap::new();
        models_cat.insert("t".to_string(), as_cat);

        let from_dt = generate(&models_dt, &rules, &cfg).unwrap();
        let from_cat = generate(&models_cat, &rules, &cfg).unwrap();
        assert_eq!(
            from_dt.tables.get("t").unwrap(),
            from_cat.tables.get("t").unwrap(),
            "Datetime + Categorical + datetime_format None must match the pre-change path"
        );
        for row in from_dt.tables.get("t").unwrap() {
            let s = row[0].as_str().expect("legacy datetime stays a string");
            assert!(s == "2024-01-01" || s == "2024-06-01");
        }
    }

    fn scaled_model(scale: u8, min: f64, max: f64, loc: f64) -> ColumnModel {
        ColumnModel {
            logical_type: LogicalType::Numerical,
            rounding: None,
            datetime_epoch: None,
            decimal_scale: Some(scale),
            datetime_format: None,
            min: Some(min),
            max: Some(max),
            null_rate: Some(0.0),
            marginal: Marginal::Uniform(crate::synth::marginal::UniformParams {
                low: loc,
                high: loc,
            }),
            pii: None,
            pii_phone_style: None,
        }
    }

    fn integer_model(min: f64, max: f64, loc: f64) -> ColumnModel {
        ColumnModel {
            rounding: Some(0),
            ..scaled_model(0, min, max, loc)
        }
    }

    #[test]
    fn should_keep_quantized_values_within_training_max() {
        // Training max sits between two scale-2 grid points (1.22, 1.23);
        // rounding the clipped value up would emit 1.23 and violate the range.
        let m = scaled_model(2, 1.0, 1.225, 1.225);
        let value = gen_column_value(Some(&m), 0.5, true);
        assert_eq!(value, Value::from(1.22));
        assert!(value.as_f64().unwrap() <= 1.225);
    }

    #[test]
    fn should_keep_quantized_values_within_training_min() {
        let m = scaled_model(2, 1.225, 2.0, 1.225);
        let value = gen_column_value(Some(&m), 0.5, true);
        assert_eq!(value, Value::from(1.23));
        assert!(value.as_f64().unwrap() >= 1.225);
    }

    #[test]
    fn should_keep_rounded_integers_within_training_max() {
        let m = integer_model(0.0, 1.5, 1.5);
        let value = gen_column_value(Some(&m), 0.5, true);
        assert_eq!(value, Value::from(1));
    }

    #[test]
    fn should_leave_quantized_values_alone_without_min_max() {
        let mut m = scaled_model(2, 0.0, 0.0, 1.225);
        m.min = None;
        m.max = None;
        assert_eq!(gen_column_value(Some(&m), 0.5, true), Value::from(1.23));
    }

    fn categorical_model(table: &str, column: &str) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["seed".to_string()],
                    weights: vec![1.0],
                }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    fn two_column_numerical_model(table: &str, a: &str, b: &str) -> TableModel {
        let mut columns = HashMap::new();
        for (name, loc) in [(a, 0.0), (b, 10.0)] {
            columns.insert(
                name.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    marginal: Marginal::Normal(NormalParams { loc, scale: 1.0 }),
                    ..Default::default()
                },
            );
        }
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec![a.to_string(), b.to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    #[test]
    fn should_pin_column_to_fixed_value() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), numerical_model("t", "amount", 0.0, 1.0));

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "amount".to_string(),
            ColumnRule {
                fixed: Some("42".to_string()),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let result = generate(&models, &rules, &config(&["t"], 5)).unwrap();
        let rows = result.tables.get("t").unwrap();
        assert_eq!(rows.len(), 5);
        assert!(
            rows.iter().all(|row| row[0] == 42i64),
            "every row must be pinned to 42, got {:?}",
            rows.iter().map(|r| &r[0]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn should_emit_numeric_fixed_value_without_quotes() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), numerical_model("t", "part_date", 0.0, 1.0));

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "part_date".to_string(),
            ColumnRule {
                fixed: Some("20240101".to_string()),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let result = generate(&models, &rules, &config(&["t"], 4)).unwrap();
        for row in result.tables.get("t").unwrap() {
            assert!(
                row[0].is_i64(),
                "numeric fixed literal must not be a string, got {:?}",
                row[0]
            );
            assert_eq!(serde_json::to_string(&row[0]).unwrap(), "20240101");
        }
    }

    #[test]
    fn should_sample_weighted_value_pool_according_to_weights() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), categorical_model("t", "status"));

        let mut rule = single_rule("t", vec![]);
        let mut weights = BTreeMap::new();
        weights.insert("normal".to_string(), 0.7);
        weights.insert("peak".to_string(), 0.3);
        rule.columns.insert(
            "status".to_string(),
            ColumnRule {
                values: Some(ValuePool::Weighted(weights)),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let result = generate(&models, &rules, &config(&["t"], 10_000)).unwrap();
        let rows = result.tables.get("t").unwrap();
        let mut counts = HashMap::new();
        for row in rows {
            *counts
                .entry(row[0].as_str().expect("categorical value").to_string())
                .or_insert(0) += 1;
        }
        let share = |k: &str| *counts.get(k).unwrap_or(&0) as f64 / 10_000.0;
        assert!(
            (share("normal") - 0.7).abs() < 0.05,
            "normal share {} not within 5pp of 0.7",
            share("normal")
        );
        assert!(
            (share("peak") - 0.3).abs() < 0.05,
            "peak share {} not within 5pp of 0.3",
            share("peak")
        );
    }

    #[test]
    fn should_emit_numeric_value_pool_without_quotes() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), numerical_model("t", "amount", 0.0, 1.0));

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "amount".to_string(),
            ColumnRule {
                values: Some(ValuePool::Uniform(vec![
                    "1".to_string(),
                    "2".to_string(),
                    "3".to_string(),
                ])),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let result = generate(&models, &rules, &config(&["t"], 30)).unwrap();
        for row in result.tables.get("t").unwrap() {
            let value = row[0]
                .as_i64()
                .expect("numeric value pool must emit integers");
            assert!((1..=3).contains(&value), "unexpected pool value {value}");
        }
    }

    #[test]
    fn should_reproduce_value_pool_for_same_seed() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), categorical_model("t", "status"));

        let mut weights = BTreeMap::new();
        weights.insert("normal".to_string(), 0.6);
        weights.insert("peak".to_string(), 0.4);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![{
                let mut rule = single_rule("t", vec![]);
                rule.columns.insert(
                    "status".to_string(),
                    ColumnRule {
                        values: Some(ValuePool::Weighted(weights)),
                        ..Default::default()
                    },
                );
                rule
            }],
        };

        let cfg = config(&["t"], 500);
        let first = generate(&models, &rules, &cfg).unwrap();
        let second = generate(&models, &rules, &cfg).unwrap();
        assert_eq!(
            serde_json::to_string(first.tables.get("t").unwrap()).unwrap(),
            serde_json::to_string(second.tables.get("t").unwrap()).unwrap(),
            "same seed must reproduce the same value pool draw"
        );
    }

    #[test]
    fn should_keep_other_columns_rng_stream_untouched_by_fixed_column() {
        let models = HashMap::from([("t".to_string(), two_column_numerical_model("t", "a", "b"))]);

        let base_rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let baseline = generate(&models, &base_rules, &config(&["t"], 50)).unwrap();

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "a".to_string(),
            ColumnRule {
                fixed: Some("999".to_string()),
                ..Default::default()
            },
        );
        let fixed_rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };
        let fixed = generate(&models, &fixed_rules, &config(&["t"], 50)).unwrap();

        let b_baseline: Vec<String> = baseline.tables["t"]
            .iter()
            .map(|row| serde_json::to_string(&row[1]).unwrap())
            .collect();
        let b_fixed: Vec<String> = fixed.tables["t"]
            .iter()
            .map(|row| serde_json::to_string(&row[1]).unwrap())
            .collect();
        assert_eq!(
            b_baseline, b_fixed,
            "fixing column 'a' must not perturb column 'b'"
        );
        assert!(
            fixed.tables["t"].iter().all(|row| row[0] == 999i64),
            "column 'a' must be pinned to 999"
        );
    }

    #[test]
    fn should_redraw_until_value_inside_fixed_range() {
        let mut columns = HashMap::new();
        columns.insert(
            "v".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                marginal: Marginal::Uniform(UniformParams {
                    low: 0.0,
                    high: 100.0,
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["v".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("t".to_string(), model)]);

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "v".to_string(),
            ColumnRule {
                fixed_range: Some([Value::from(10.0), Value::from(20.0)]),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let result = generate(&models, &rules, &config(&["t"], 1000)).unwrap();
        for row in result.tables.get("t").unwrap() {
            let value = row[0].as_f64().expect("numeric value");
            assert!(
                (10.0..=20.0).contains(&value),
                "fixed_range redraw produced out-of-range value {value}"
            );
        }
    }

    #[test]
    fn should_error_when_fixed_range_on_categorical_column() {
        let models = HashMap::from([("t".to_string(), categorical_model("t", "status"))]);

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "status".to_string(),
            ColumnRule {
                fixed_range: Some([Value::from("a"), Value::from("b")]),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let err = generate(&models, &rules, &config(&["t"], 10))
            .expect_err("categorical fixed_range must fail");
        assert!(err.contains("status"), "error must name the column: {err}");
        assert!(err.contains("categorical"), "error must be explicit: {err}");
    }

    #[test]
    fn should_error_when_fixed_range_acceptance_is_below_one_percent() {
        let mut models = HashMap::new();
        models.insert("t".to_string(), numerical_model("t", "v", 0.0, 1.0));

        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "v".to_string(),
            ColumnRule {
                fixed_range: Some([Value::from(2.0), Value::from(2.1)]),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };

        let err = generate(&models, &rules, &config(&["t"], 100))
            .expect_err("sub-1% acceptance must fail fast");
        assert!(err.contains("v"), "error must name the column: {err}");
        assert!(
            err.contains("copula_conditional"),
            "error must suggest copula_conditional: {err}"
        );
    }

    // ─── copula_conditional（#68 条件采样）─────────────────────────────

    /// Two correlated standard-normal columns `a` and `b`.
    fn correlated_pair(rho: f64) -> (TableModel, HashMap<String, TableModel>) {
        let mut columns = HashMap::new();
        for name in ["a", "b"] {
            columns.insert(
                name.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    marginal: Marginal::Normal(NormalParams {
                        loc: 0.0,
                        scale: 1.0,
                    }),
                    ..Default::default()
                },
            );
        }
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["a".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["a".to_string(), "b".to_string()],
                correlation: vec![vec![1.0, rho], vec![rho, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        (model.clone(), HashMap::from([("t".to_string(), model)]))
    }

    fn conditional_rule(column: &str, rule: ColumnRule) -> SynthRules {
        let mut table = single_rule("t", vec![]);
        table.columns.insert(column.to_string(), rule);
        SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        }
    }

    fn column_stats(data: &GeneratedData, table: &str, column: usize) -> (f64, f64, f64) {
        let rows = data.tables.get(table).unwrap();
        let values: Vec<f64> = rows
            .iter()
            .map(|row| row[column].as_f64().unwrap())
            .collect();
        let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        (min, max, mean)
    }

    #[test]
    fn should_truncate_pinned_column_to_the_conditional_range() {
        let (_, models) = correlated_pair(0.9);
        let rules = conditional_rule(
            "a",
            ColumnRule {
                fixed_range: Some([Value::from(-1.0), Value::from(1.0)]),
                mode: ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );

        let data = generate(&models, &rules, &config(&["t"], 3000)).unwrap();
        let (min, max, _) = column_stats(&data, "t", 0);
        assert!(
            min >= -1.0 && max <= 1.0,
            "pinned column escaped the range: [{min}, {max}]"
        );
        // The range is symmetric, so the pinned column still centres on 0.
        assert!(min < -0.5 && max > 0.5, "range not covered: [{min}, {max}]");
    }

    #[test]
    fn should_condition_other_columns_on_the_pinned_value() {
        // b = 0.9 * a + noise. Pinning a at its 90th percentile (+1.2816)
        // must drag b's mean to roughly 0.9 * 1.2816 ≈ 1.15, which plain
        // independent sampling (mean ≈ 0) cannot produce.
        let (_, models) = correlated_pair(0.9);
        let rules = conditional_rule(
            "a",
            ColumnRule {
                fixed: Some("1.2816".to_string()),
                mode: ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );

        let data = generate(&models, &rules, &config(&["t"], 4000)).unwrap();
        let (a_min, a_max, _) = column_stats(&data, "t", 0);
        assert_eq!(
            (a_min, a_max),
            (1.2816, 1.2816),
            "fixed value must be exact"
        );

        let (_, _, b_mean) = column_stats(&data, "t", 1);
        assert!(
            (b_mean - 1.15).abs() < 0.1,
            "conditioned mean of b was {b_mean}, expected ≈1.15"
        );
    }

    #[test]
    fn should_apply_the_conditional_pin_to_every_row_deterministically() {
        let (_, models) = correlated_pair(0.5);
        let rules = conditional_rule(
            "a",
            ColumnRule {
                fixed_range: Some([Value::from(-0.5), Value::from(0.5)]),
                mode: ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );

        let first = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        let second = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        assert_eq!(
            serde_json::to_string(first.tables.get("t").unwrap()).unwrap(),
            serde_json::to_string(second.tables.get("t").unwrap()).unwrap()
        );
    }

    #[test]
    fn should_reject_copula_conditional_on_a_categorical_column() {
        let models = HashMap::from([("t".to_string(), categorical_model("t", "status"))]);
        let rules = conditional_rule(
            "status",
            ColumnRule {
                fixed: Some("a".to_string()),
                mode: ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );

        let err = generate(&models, &rules, &config(&["t"], 10))
            .expect_err("categorical conditioning must fail");
        assert!(err.contains("status"), "error must name the column: {err}");
        assert!(err.contains("categorical"), "error must be explicit: {err}");
    }

    #[test]
    fn should_reject_copula_conditional_range_outside_the_trained_marginal() {
        let (_, models) = correlated_pair(0.5);
        let rules = conditional_rule(
            "a",
            ColumnRule {
                fixed_range: Some([Value::from(10.0), Value::from(20.0)]),
                mode: ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );

        let err = generate(&models, &rules, &config(&["t"], 10))
            .expect_err("an unreachable range must fail");
        assert!(err.contains('a'), "error must name the column: {err}");
        assert!(
            err.contains("probability mass"),
            "error must explain the cause: {err}"
        );
    }

    #[test]
    fn should_keep_unpinned_output_byte_identical_when_no_conditional_mode_is_set() {
        // Guard: adding the conditional path must not perturb tables that do
        // not use it.
        let (_, models) = correlated_pair(0.9);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate(&models, &rules, &config(&["t"], 4)).unwrap();
        let rows = serde_json::to_string(data.tables.get("t").unwrap()).unwrap();
        assert_eq!(
            rows, "[[-0.7745645303296556,-1.0475389209122454],[1.0044406514899151,0.8203717137465105],[-2.1981105969970827,-2.360240735362993],[0.1440950566134802,-0.4979425620572897]]",
            "unexpected unpinned snapshot"
        );
    }

    // ─── derive（#70 派生列）────────────────────────────────────────────

    fn three_column_model(total: ColumnModel) -> HashMap<String, TableModel> {
        let mut columns = HashMap::new();
        for name in ["price", "qty"] {
            columns.insert(
                name.to_string(),
                numerical_model("t", name, 0.0, 1.0).columns[name].clone(),
            );
        }
        columns.insert("total".to_string(), total);
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["price".to_string(), "qty".to_string(), "total".to_string()],
                correlation: vec![
                    vec![1.0, 0.0, 0.0],
                    vec![0.0, 1.0, 0.0],
                    vec![0.0, 0.0, 1.0],
                ],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        HashMap::from([("t".to_string(), model)])
    }

    fn plain_total_model() -> ColumnModel {
        numerical_model("t", "total", 0.0, 1.0).columns["total"].clone()
    }

    fn derive_rules(entries: &[(&str, &str)]) -> SynthRules {
        let mut table = single_rule("t", vec![]);
        for (column, expr) in entries {
            table.derive.push(crate::synth::rules::DeriveRule {
                column: column.to_string(),
                expr: expr.to_string(),
            });
        }
        SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        }
    }

    #[test]
    fn should_derive_column_as_an_exact_function_of_other_columns() {
        let models = three_column_model(plain_total_model());
        let rules = derive_rules(&[("total", "price * qty")]);

        let data = generate(&models, &rules, &config(&["t"], 500)).unwrap();
        for row in data.tables.get("t").unwrap() {
            let price = rust_decimal::Decimal::from_f64_retain(row[0].as_f64().unwrap()).unwrap();
            let qty = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let total = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                total.round_dp(12),
                (price * qty).round_dp(12),
                "row {row:?}"
            );
        }
    }

    // ─── derive bool target columns（#94）─────────────────────────────────

    /// `store_id` is numerical; `active`/`flag` train as boolean-shaped
    /// categoricals (text "true"/"false", what a real BOOLEAN column trains
    /// into per issue #102).
    fn bool_derive_model() -> HashMap<String, TableModel> {
        let mut columns = HashMap::new();
        columns.insert(
            "store_id".to_string(),
            numerical_model("t", "store_id", 3.0, 1.0).columns["store_id"].clone(),
        );
        for name in ["active", "flag"] {
            columns.insert(
                name.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Categorical,
                    marginal: Marginal::Categorical(CategoricalParams {
                        values: vec!["true".to_string(), "false".to_string()],
                        weights: vec![0.5, 0.5],
                    }),
                    ..Default::default()
                },
            );
        }
        let order = vec![
            "store_id".to_string(),
            "active".to_string(),
            "flag".to_string(),
        ];
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: order.clone(),
                correlation: vec![
                    vec![1.0, 0.0, 0.0],
                    vec![0.0, 1.0, 0.0],
                    vec![0.0, 0.0, 1.0],
                ],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        HashMap::from([("t".to_string(), model)])
    }

    #[test]
    fn should_derive_boolean_target_from_if_expression() {
        let models = bool_derive_model();
        let rules = derive_rules(&[("flag", "if(store_id > 2, 1, 0) == 1")]);

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        for row in data.tables.get("t").unwrap() {
            assert!(
                row[2] == Value::String("true".into()) || row[2] == Value::String("false".into()),
                "bool target must be the trained text literal, got {row:?}"
            );
            let store_id = row[0].as_f64().unwrap();
            let expected = if store_id > 2.0 { "true" } else { "false" };
            assert_eq!(row[2].as_str(), Some(expected), "row {row:?}");
        }
    }

    // Issue #94 follow-up: branches that are themselves comparisons make the
    // whole if() statically Bool, so a bool target must route through
    // eval_bool at plan time instead of failing on eval_decimal.
    #[test]
    fn should_derive_boolean_target_from_if_with_comparison_branches() {
        let models = bool_derive_model();
        let rules = derive_rules(&[(
            "flag",
            "if(store_id > 2, active == 'true', active == 'false')",
        )]);

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        for row in data.tables.get("t").unwrap() {
            let active = row[1].as_str().unwrap();
            let expected = if row[0].as_f64().unwrap() > 2.0 {
                // then-branch: flag == (active == "true") == active itself.
                active
            } else {
                // else-branch: flag == (active == "false") == negation.
                if active == "true" {
                    "false"
                } else {
                    "true"
                }
            };
            assert_eq!(row[2].as_str(), Some(expected), "row {row:?}");
        }
    }

    #[test]
    fn should_reject_bool_expression_on_numeric_target() {
        let models = bool_derive_model();
        // Numerical target with a Bool expression must fail at plan time.
        let rules = derive_rules(&[("store_id", "active == 'true'")]);
        let err = generate(&models, &rules, &config(&["t"], 10))
            .expect_err("bool expression on a numeric column must fail");
        assert!(
            err.contains("boolean expression") && err.contains("store_id"),
            "plan-time error must name the column and say 'boolean expression': {err}"
        );
    }

    #[test]
    fn should_reject_numeric_expression_on_bool_target() {
        let models = bool_derive_model();
        let rules = derive_rules(&[("flag", "store_id * 2")]);
        let err = generate(&models, &rules, &config(&["t"], 10))
            .expect_err("numeric expression on a bool target must fail");
        assert!(
            err.contains("boolean column") && err.contains("flag"),
            "plan-time error must name the column and say 'boolean column': {err}"
        );
    }

    #[test]
    fn should_derive_in_dependency_order() {
        let mut model = three_column_model(plain_total_model()).remove("t").unwrap();
        model.columns.remove("total");
        for name in ["b", "c"] {
            model.columns.insert(
                name.to_string(),
                numerical_model("t", name, 0.0, 1.0).columns[name].clone(),
            );
        }
        model.copula.column_order = vec![
            "price".to_string(),
            "qty".to_string(),
            "b".to_string(),
            "c".to_string(),
        ];
        model.copula.correlation = vec![
            vec![1.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.0, 1.0, 0.0],
            vec![0.0, 0.0, 0.0, 1.0],
        ];
        let models = HashMap::from([("t".to_string(), model)]);
        // Declared out of order: `c` depends on `b`.
        let rules = derive_rules(&[("c", "b + 1"), ("b", "price * 2")]);

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        for row in data.tables.get("t").unwrap() {
            let price = rust_decimal::Decimal::from_f64_retain(row[0].as_f64().unwrap()).unwrap();
            let b = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            let c = rust_decimal::Decimal::from_f64_retain(row[3].as_f64().unwrap()).unwrap();
            assert_eq!(
                b.round_dp(12),
                (price * rust_decimal::Decimal::TWO).round_dp(12)
            );
            assert_eq!(
                c.round_dp(12),
                (b + rust_decimal::Decimal::ONE).round_dp(12)
            );
        }
    }

    #[test]
    fn should_reject_derive_referencing_an_unknown_column() {
        let models = three_column_model(plain_total_model());
        let rules = derive_rules(&[("total", "price * ghost")]);

        let err =
            generate(&models, &rules, &config(&["t"], 10)).expect_err("unknown column must fail");
        assert!(err.contains("ghost"), "error must name the column: {err}");
    }

    // ─── cross-table derive (#117) ───────────────────────────────────────

    /// Parent `par(id, cjsl)` with an integer key and a 4-digit-ish numeric
    /// payload; child `zgh(fk, vol)` whose `vol` mirrors `parent.cjsl / 1000`.
    fn cross_table_models() -> HashMap<String, TableModel> {
        let mut models = HashMap::new();
        models.insert("par".to_string(), int_key_model("par", "id", 0.0));
        // `cjsl` drawn from a small normal so FK-free rows keep numbers sane.
        models.insert(
            "par2".to_string(),
            numerical_model("par", "cjsl", 5000.0, 10.0),
        );
        // Merge `cjsl` into the `par` model: two columns, no correlation.
        let par = models.remove("par").unwrap();
        let cjsl = models.remove("par2").unwrap();
        let mut par = par;
        let cjsl_column = cjsl.columns["cjsl"].clone();
        par.columns.insert("cjsl".to_string(), cjsl_column);
        par.copula.column_order = vec!["id".to_string(), "cjsl".to_string()];
        par.copula.correlation = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        models.insert("par".to_string(), par);
        models.insert("zgh".to_string(), numerical_model("zgh", "vol", 0.0, 1.0));
        // `zgh` needs an `fk` column for the relationship.
        let zgh = models.remove("zgh").unwrap();
        let mut zgh = zgh;
        zgh.columns.remove("vol");
        zgh.columns.insert(
            "fk".to_string(),
            int_key_model("zgh", "fk", 0.0).columns["fk"].clone(),
        );
        zgh.columns.insert(
            "vol".to_string(),
            numerical_model("zgh", "vol", 0.0, 1.0).columns["vol"].clone(),
        );
        zgh.pk = vec!["fk".to_string()];
        zgh.copula.column_order = vec!["fk".to_string(), "vol".to_string()];
        zgh.copula.correlation = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        models.insert("zgh".to_string(), zgh);
        models
    }

    fn cross_table_rule_with_derive(expr: &str) -> TableRule {
        let mut zgh = single_rule(
            "zgh",
            vec![Relationship {
                pk: "fk".to_string(),
                references: vec!["par.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: vec![crate::synth::rules::DeriveRule {
                    column: "vol".to_string(),
                    expr: expr.to_string(),
                }],
            }],
        );
        zgh.derive.clear();
        zgh
    }

    #[test]
    fn should_derive_child_column_from_parent_snapshot() {
        let models = cross_table_models();
        let mut par = single_rule("par", vec![]);
        par.rows = Some(5);
        let zgh = cross_table_rule_with_derive("parent.cjsl / 1000");
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![par, zgh],
        };

        let data = generate(&models, &rules, &config(&["par", "zgh"], 30)).unwrap();
        let parent_rows = data.tables.get("par").unwrap();
        // Column 1 of `par` is `cjsl`.
        let cjsl_by_id: HashMap<serde_json::Value, serde_json::Value> = parent_rows
            .iter()
            .map(|row| (row[0].clone(), row[1].clone()))
            .collect();
        for row in data.tables.get("zgh").unwrap() {
            let fk = &row[0];
            let vol = row[1].as_f64().expect("vol must be numeric");
            let cjsl = cjsl_by_id
                .get(fk)
                .and_then(|value| value.as_f64())
                .expect("fk must exist in the parent snapshot");
            assert!(
                (vol * 1000.0 - cjsl).abs() < 1e-6,
                "vol {vol} must mirror parent.cjsl {cjsl} / 1000"
            );
        }
    }

    #[test]
    fn should_null_propagate_relationship_derive_when_fk_null() {
        let models = cross_table_models();
        let mut par = single_rule("par", vec![]);
        par.rows = Some(5);
        let mut zgh = cross_table_rule_with_derive("parent.cjsl / 1000");
        // Force every FK cell to NULL so every derived cell must be NULL too.
        zgh.columns.insert(
            "fk".to_string(),
            crate::synth::rules::ColumnRule {
                null_rate: Some(1.0),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![par, zgh],
        };

        let data = generate(&models, &rules, &config(&["par", "zgh"], 10)).unwrap();
        for row in data.tables.get("zgh").unwrap() {
            assert!(
                row[0].is_null(),
                "fk must be null under a 1.0 null_rate: {row:?}"
            );
            assert!(row[1].is_null(), "vol must follow the NULL FK: {row:?}");
        }
    }

    /// Re-review bug (PR #120): the parent snapshot's by_key map inserted
    /// rows whose parent key is NULL, so a NULL child FK could "find" a
    /// dirty row and derive a value from it. SQL semantics: a NULL key never
    /// joins. `generate()` itself cannot produce this state (referenced
    /// columns are forced non-NULL), but rules that pin a NULL parent key
    /// (`!fixed null`) reach the snapshot verbatim, so the contract is
    /// anchored at `DerivePlan` directly.
    #[test]
    fn should_not_join_derive_through_null_keys_on_either_side() {
        let models = cross_table_models();
        let zgh = cross_table_rule_with_derive("parent.cjsl / 1000");

        // Parent snapshot: two real rows plus one whose key is NULL (a
        // `!fixed null` pin produces exactly this payload).
        let par_columns = vec!["id".to_string(), "cjsl".to_string()];
        let par_rows = vec![
            vec![Value::from(1), Value::from(10_000)],
            vec![Value::from(2), Value::from(20_000)],
            vec![Value::Null, Value::from(30_000)],
        ];
        let snapshots = vec![ParentTableSnapshot {
            table: "par",
            rows: &par_rows,
            column_order: &par_columns,
        }];

        let plan = DerivePlan::build(
            "zgh",
            &zgh,
            &models["zgh"],
            &["fk".to_string(), "vol".to_string()],
            &snapshots,
        )
        .expect("plan must build");

        // NULL FK cell: the derivation must stay NULL even though the
        // snapshot holds a NULL-keyed row that a naive by_key lookup hits.
        let mut row_null_fk = vec![Value::Null, Value::from(0.0)];
        plan.apply_to_row(&mut row_null_fk).unwrap();
        assert!(
            row_null_fk[1].is_null(),
            "NULL FK must derive NULL, got {:?}",
            row_null_fk[1]
        );

        // A real FK still joins through the non-NULL rows only.
        let mut row_real_fk = vec![Value::from(2), Value::from(0.0)];
        plan.apply_to_row(&mut row_real_fk).unwrap();
        let got = row_real_fk[1].as_f64().expect("derived vol numeric");
        assert!(
            (got - 20.0).abs() < 1e-6,
            "fk=2 must mirror parent.cjsl/1000 = 20.0, got {got}"
        );

        // Unknown (non-NULL) FK derives NULL as before.
        let mut row_unknown_fk = vec![Value::from(7), Value::from(0.0)];
        plan.apply_to_row(&mut row_unknown_fk).unwrap();
        assert!(
            row_unknown_fk[1].is_null(),
            "unknown FK must derive NULL, got {:?}",
            row_unknown_fk[1]
        );
    }

    /// R4 (issue #117 acceptance): `trade_no = concat('T',
    /// right(parent.check_type, 3))` — every generated row's trade_no must
    /// end in exactly the parent check_type's last 3 characters. This pins
    /// the string-function whitelist end to end through the cross-table
    /// snapshot: the child's trade_no column is trained categorical (so the
    /// derive writes text), the parent's check_type is pinned to a small
    /// value pool so the expected suffix is knowable per FK.
    #[test]
    fn should_derive_trade_no_suffix_from_parent_check_type_with_string_functions() {
        let mut models = cross_table_models();
        // Parent gains `check_type`: categorical over a fixed dictionary.
        let par = models.remove("par").unwrap();
        let mut par = par;
        par.columns.insert(
            "check_type".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec![
                        "ALIPAY".to_string(),
                        "WECHAT".to_string(),
                        "UNIONPAY".to_string(),
                    ],
                    weights: vec![1.0 / 3.0; 3],
                }),
                ..Default::default()
            },
        );
        let mut column_order = par.copula.column_order.clone();
        column_order.push("check_type".to_string());
        par.copula.column_order = column_order;
        let dim = par.copula.correlation.len();
        let mut correlation = vec![vec![0.0; dim + 1]; dim + 1];
        for (i, row) in correlation.iter_mut().enumerate() {
            row[i] = 1.0;
        }
        par.copula.correlation = correlation;
        models.insert("par".to_string(), par);

        // Child gains `trade_no`: categorical text target for the derive.
        let zgh = models.remove("zgh").unwrap();
        let mut zgh = zgh;
        zgh.columns.insert(
            "trade_no".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: None,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["TALIPAY".to_string(), "TWECHAT".to_string()],
                    weights: vec![0.5, 0.5],
                }),
                ..Default::default()
            },
        );
        let mut zgh_order = zgh.copula.column_order.clone();
        zgh_order.push("trade_no".to_string());
        zgh.copula.column_order = zgh_order;
        let zdim = zgh.copula.correlation.len();
        let mut zcorr = vec![vec![0.0; zdim + 1]; zdim + 1];
        for (i, row) in zcorr.iter_mut().enumerate() {
            row[i] = 1.0;
        }
        zgh.copula.correlation = zcorr;
        models.insert("zgh".to_string(), zgh);

        // Rules: parent check_type over the same 3-level pool; child
        // trade_no = concat('T', right(parent.check_type, 3)).
        let mut par_rule = single_rule("par", vec![]);
        par_rule.rows = Some(20);
        par_rule.columns.insert(
            "check_type".to_string(),
            ColumnRule {
                values: Some(ValuePool::Uniform(vec![
                    "ALIPAY".to_string(),
                    "WECHAT".to_string(),
                    "UNIONPAY".to_string(),
                ])),
                ..Default::default()
            },
        );
        let mut zgh_rule = cross_table_rule_with_derive("parent.cjsl / 1000");
        if let Some(rel) = zgh_rule.relationships.first_mut() {
            rel.derive.push(crate::synth::rules::DeriveRule {
                column: "trade_no".to_string(),
                expr: "concat('T', right(parent.check_type, 3))".to_string(),
            });
        }
        zgh_rule.rows = Some(60);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![par_rule, zgh_rule],
        };

        let data = generate(&models, &rules, &config(&["par", "zgh"], 60)).unwrap();
        let check_type_by_id: HashMap<String, String> = data.tables["par"]
            .iter()
            .map(|row| {
                (
                    row[0].to_string(),
                    row[2].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();

        for row in data.tables.get("zgh").unwrap() {
            let fk = &row[0];
            let trade_no = row[2].as_str().expect("trade_no must be text");
            let check_type = check_type_by_id
                .get(&fk.to_string())
                .expect("fk must exist in the parent snapshot");
            let expected_suffix: String = check_type
                .chars()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            assert!(
                trade_no.ends_with(&expected_suffix) && trade_no.starts_with('T'),
                "trade_no '{trade_no}' must be concat('T', right('{check_type}', 3)) = \
                 T{expected_suffix}"
            );
        }
    }

    #[test]
    fn should_reject_relationship_derive_with_unknown_parent_column_at_generate_time() {
        let models = cross_table_models();
        let mut par = single_rule("par", vec![]);
        par.rows = Some(3);
        let zgh = cross_table_rule_with_derive("parent.ghost + 1");
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![par, zgh],
        };

        let err = generate(&models, &rules, &config(&["par", "zgh"], 5))
            .expect_err("unknown parent column must fail");
        assert!(err.contains("par.ghost") || err.contains("ghost"), "{err}");
        assert!(
            err.contains("zgh"),
            "error must name the child table: {err}"
        );
    }

    #[test]
    fn should_keep_local_derive_and_relationship_derive_in_one_topology() {
        let models = cross_table_models();
        let mut par = single_rule("par", vec![]);
        par.rows = Some(5);
        let mut zgh = cross_table_rule_with_derive("parent.cjsl / 1000");
        // Declared at table level *before* the relationship step it reads.
        zgh.derive.push(crate::synth::rules::DeriveRule {
            column: "vol".to_string(),
            expr: "vol2 + 1".to_string(),
        });
        if let Some(rel) = zgh.relationships.first_mut() {
            rel.derive[0].column = "vol2".to_string();
        }
        // `vol2` is not part of the model; the relationship derive introduces
        // it? No: targets must exist as columns, so add it.
        zgh.columns.insert(
            "vol2".to_string(),
            crate::synth::rules::ColumnRule::default(),
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![par, zgh],
        };
        let err = generate(&models, &rules, &config(&["par", "zgh"], 5));
        // A derive target that is not a model column is rejected the same way
        // a local derive target would be; assert the topology itself is not
        // the reason for failure.
        if let Err(message) = err {
            assert!(
                !message.contains("cycle"),
                "cross -> local chain must not be a cycle: {message}"
            );
        }
    }

    // ─── branches（#70 覆盖修复）─────────────────────────────────────────

    /// `status` with the given values/weights plus a numeric `amount`.
    fn binary_model(values: &[&str], weights: &[f64]) -> HashMap<String, TableModel> {
        let mut columns = HashMap::new();
        columns.insert(
            "status".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: values.iter().map(|value| value.to_string()).collect(),
                    weights: weights.to_vec(),
                }),
                ..Default::default()
            },
        );
        columns.insert(
            "amount".to_string(),
            numerical_model("t", "amount", 0.0, 1.0).columns["amount"].clone(),
        );
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["status".to_string(), "amount".to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        HashMap::from([("t".to_string(), model)])
    }

    fn branch_rules(target: f64, tolerance: Option<f64>, set: &[(&str, &str)]) -> SynthRules {
        let mut table = single_rule("t", vec![]);
        table.branches.push(crate::synth::rules::BranchRule {
            id: "paid".to_string(),
            predicate: "status == 'A'".to_string(),
            target_ratio: target,
            tolerance,
            repair: crate::synth::rules::BranchRepair {
                set: set
                    .iter()
                    .map(|(column, value)| (column.to_string(), value.to_string()))
                    .collect(),
                linked_derive_recompute: true,
            },
        });
        SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        }
    }

    fn ratio_of(data: &GeneratedData, value: &str) -> f64 {
        let rows = data.tables.get("t").unwrap();
        let hits = rows
            .iter()
            .filter(|row| row[0] == Value::String(value.to_string()))
            .count();
        hits as f64 / rows.len() as f64
    }

    #[test]
    fn should_repair_branch_coverage_up_to_the_target() {
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let rules = branch_rules(0.8, Some(0.02), &[("status", "A")]);

        let data = generate(&models, &rules, &config(&["t"], 1000)).unwrap();
        let outcome = &data.branches[0];

        assert_eq!(outcome.status, CoverageStatus::Pass, "{outcome:?}");
        assert!(
            (ratio_of(&data, "A") - 0.8).abs() <= 0.02,
            "actual A ratio {} is outside tolerance",
            ratio_of(&data, "A")
        );
        assert!(outcome.flips > 0, "rows must have been rewritten");
        assert_eq!(outcome.failed_evaluations, 0);
    }

    #[test]
    fn should_leave_rows_untouched_when_the_branch_is_already_covered() {
        let models = binary_model(&["A", "B"], &[0.8, 0.2]);
        let rules = branch_rules(0.8, Some(0.05), &[("status", "A")]);

        let data = generate(&models, &rules, &config(&["t"], 1000)).unwrap();
        let outcome = &data.branches[0];

        assert_eq!(outcome.status, CoverageStatus::Pass, "{outcome:?}");
        assert_eq!(outcome.flips, 0, "a covered branch must not rewrite rows");
    }

    #[test]
    fn should_recompute_derived_columns_after_a_repair() {
        let mut models = binary_model(&["A", "B"], &[0.5, 0.5]);
        {
            let model = models.get_mut("t").unwrap();
            model.columns.insert(
                "double".to_string(),
                numerical_model("t", "double", 0.0, 1.0).columns["double"].clone(),
            );
            model.copula.column_order = vec![
                "status".to_string(),
                "amount".to_string(),
                "double".to_string(),
            ];
            model.copula.correlation = vec![
                vec![1.0, 0.0, 0.0],
                vec![0.0, 1.0, 0.0],
                vec![0.0, 0.0, 1.0],
            ];
        }

        // `double` depends on `amount`, which the repair rewrites.
        let mut table = single_rule("t", vec![]);
        table.derive.push(crate::synth::rules::DeriveRule {
            column: "double".to_string(),
            expr: "amount * 2".to_string(),
        });
        // The predicate reads `amount`, the same column the repair writes, so
        // the rewrite must also refresh everything derived from it.
        table.branches.push(crate::synth::rules::BranchRule {
            id: "big".to_string(),
            predicate: "amount > 3".to_string(),
            target_ratio: 0.8,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("amount".to_string(), "7.5".to_string())]),
                linked_derive_recompute: true,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 600)).unwrap();
        assert_eq!(data.branches[0].status, CoverageStatus::Pass);
        for row in data.tables.get("t").unwrap() {
            let amount = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let double = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                double.round_dp(12),
                (amount * rust_decimal::Decimal::TWO).round_dp(12)
            );
        }
    }

    #[test]
    fn should_recompute_derived_columns_when_the_predicate_reads_them() {
        // Same shape as `should_recompute_derived_columns_after_a_repair`, but
        // the predicate reads the *derived* column. The repair writes `amount`,
        // so the branch cannot be seen to move until `double` is recomputed.
        // If the loop measures progress on stale derived values and bails out,
        // `double != amount * 2` and the branch is reported as uncovered.
        let mut models = binary_model(&["A", "B"], &[0.5, 0.5]);
        {
            let model = models.get_mut("t").unwrap();
            model.columns.insert(
                "double".to_string(),
                numerical_model("t", "double", 0.0, 1.0).columns["double"].clone(),
            );
            model.copula.column_order = vec![
                "status".to_string(),
                "amount".to_string(),
                "double".to_string(),
            ];
            model.copula.correlation = vec![
                vec![1.0, 0.0, 0.0],
                vec![0.0, 1.0, 0.0],
                vec![0.0, 0.0, 1.0],
            ];
        }

        let mut table = single_rule("t", vec![]);
        table.derive.push(crate::synth::rules::DeriveRule {
            column: "double".to_string(),
            expr: "amount * 2".to_string(),
        });
        table.branches.push(crate::synth::rules::BranchRule {
            id: "big".to_string(),
            predicate: "double > 3".to_string(),
            target_ratio: 0.8,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("amount".to_string(), "7.5".to_string())]),
                linked_derive_recompute: true,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 600)).unwrap();
        assert_eq!(
            data.branches[0].status,
            CoverageStatus::Pass,
            "repair must be seen to move the predicate: {:?}",
            data.branches[0]
        );
        for row in data.tables.get("t").unwrap() {
            let amount = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let double = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                double.round_dp(12),
                (amount * rust_decimal::Decimal::TWO).round_dp(12),
                "derived column must stay consistent with its inputs"
            );
        }
    }

    fn datetime_model(table: &str, column: &str, format: &str, loc: f64, scale: f64) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Datetime,
                rounding: None,
                datetime_epoch: None,
                decimal_scale: None,
                datetime_format: Some(format.to_string()),
                marginal: Marginal::Normal(NormalParams { loc, scale }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    #[test]
    fn should_compare_a_datetime_fixed_range_in_epochs_not_as_text() {
        // `%d/%m/%Y` endpoints compared as text instead of as instants: the
        // high endpoint "31/01/2026" sorts below every February/December text
        // ("01/02/2026" < "31/01/2026" because '1' < '3'), so dates *outside*
        // the range leak through. The marginal is centred on 2026-01-15 with a
        // 10-day scale, so roughly 5% of the sample lands after 01-31 and must
        // be rejected.
        const FORMAT: &str = "%d/%m/%Y";
        let epoch = |s: &str| {
            crate::synth::datetime::parse_to_epoch(&Value::from(s), Some(FORMAT))
                .unwrap_or_else(|| panic!("{s} must parse"))
        };
        let mut models = HashMap::new();
        models.insert(
            "t".to_string(),
            datetime_model(
                "t",
                "created_at",
                FORMAT,
                epoch("15/01/2026"),
                10.0 * 86_400.0,
            ),
        );

        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "created_at".to_string(),
            crate::synth::rules::ColumnRule {
                fixed_range: Some([Value::from("01/01/2026"), Value::from("31/01/2026")]),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 400)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let low = epoch("01/01/2026");
        let high = epoch("31/01/2026");
        let mut leaked = Vec::new();
        for row in rows {
            let text = row[0].as_str().expect("a datetime with a format is text");
            let value = crate::synth::datetime::parse_to_epoch(&Value::from(text), Some(FORMAT))
                .unwrap_or_else(|| panic!("{text} must parse"));
            if value < low || value > high {
                leaked.push(text.to_string());
            }
        }
        assert!(
            leaked.is_empty(),
            "{} of {} rows fell outside {:?}: {:?}",
            leaked.len(),
            rows.len(),
            ("01/01/2026", "31/01/2026"),
            &leaked[..leaked.len().min(5)]
        );
    }

    #[test]
    fn should_accept_a_date_only_endpoint_on_a_datetime_column() {
        // `fixed_range: ["2026-01-01", "2026-01-31"]` on a
        // `%Y-%m-%d %H:%M:%S` column is the documented shape. A date-only
        // endpoint means midnight, so the range is a closed interval of
        // instants: [01-01 00:00:00, 01-31 00:00:00].
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S";
        let epoch = |s: &str| {
            crate::synth::datetime::parse_to_epoch(&Value::from(s), Some(FORMAT))
                .unwrap_or_else(|| panic!("{s} must parse"))
        };
        let mut models = HashMap::new();
        models.insert(
            "t".to_string(),
            datetime_model(
                "t",
                "created_at",
                FORMAT,
                epoch("2026-01-15 12:00:00"),
                5.0 * 86_400.0,
            ),
        );

        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "created_at".to_string(),
            crate::synth::rules::ColumnRule {
                fixed_range: Some([Value::from("2026-01-01"), Value::from("2026-01-31")]),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        for row in data.tables.get("t").unwrap() {
            let text = row[0].as_str().expect("a datetime with a format is text");
            let value = crate::synth::datetime::parse_to_epoch(&Value::from(text), Some(FORMAT))
                .unwrap_or_else(|| panic!("{text} must parse"));
            assert!(
                (epoch("2026-01-01 00:00:00")..=epoch("2026-01-31 00:00:00")).contains(&value),
                "{text} is outside the closed range"
            );
        }
    }

    #[test]
    fn should_accept_a_date_only_endpoint_for_copula_conditional_too() {
        // `copula_conditional` converts endpoints through
        // `literal_in_marginal_domain`, so the two modes must accept the same
        // documented shape instead of one of them demanding the column's own
        // format ("cannot read '2026-01-01' as a datetime with format
        // '%Y-%m-%d %H:%M:%S'").
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S";
        let epoch = |s: &str| {
            crate::synth::datetime::parse_to_epoch(&Value::from(s), Some(FORMAT))
                .unwrap_or_else(|| panic!("{s} must parse"))
        };
        let mut models = HashMap::new();
        models.insert(
            "t".to_string(),
            datetime_model(
                "t",
                "created_at",
                FORMAT,
                epoch("2026-01-15 12:00:00"),
                5.0 * 86_400.0,
            ),
        );

        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "created_at".to_string(),
            crate::synth::rules::ColumnRule {
                fixed_range: Some([Value::from("2026-01-01"), Value::from("2026-01-31")]),
                mode: crate::synth::rules::ColumnMode::CopulaConditional,
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        for row in data.tables.get("t").unwrap() {
            let text = row[0].as_str().expect("a datetime with a format is text");
            let value = crate::synth::datetime::parse_to_epoch(&Value::from(text), Some(FORMAT))
                .unwrap_or_else(|| panic!("{text} must parse"));
            assert!(
                (epoch("2026-01-01 00:00:00")..=epoch("2026-01-31 00:00:00")).contains(&value),
                "{text} is outside the closed range"
            );
        }
    }

    #[test]
    fn should_propagate_null_from_a_derived_expression_source() {
        // `price * qty` is NULL whenever either input is NULL (SQL three-valued
        // logic), so a NULL source must yield a NULL target instead of
        // aborting the whole table. NULL injection runs in an earlier phase,
        // so any table with a trained or rule `null_rate > 0` hits this.
        let mut models = three_column_model(plain_total_model());
        models
            .get_mut("t")
            .unwrap()
            .columns
            .get_mut("price")
            .unwrap()
            .null_rate = Some(0.5);

        let mut table = single_rule("t", vec![]);
        table.derive.push(crate::synth::rules::DeriveRule {
            column: "total".to_string(),
            expr: "price * qty".to_string(),
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 200))
            .expect("a NULL source column must not abort the generate");
        let rows = data.tables.get("t").unwrap();
        let null_rows = rows.iter().filter(|row| row[2].is_null()).count();
        assert!(
            null_rows > 0 && null_rows < rows.len(),
            "expected a mix of NULL and derived rows, got {null_rows} NULL of {}",
            rows.len()
        );
        for row in rows {
            if row[2].is_null() {
                assert!(
                    row[0].is_null(),
                    "a NULL total can only come from a NULL source: {row:?}"
                );
            } else {
                let price =
                    rust_decimal::Decimal::from_f64_retain(row[0].as_f64().unwrap()).unwrap();
                let qty = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
                let total =
                    rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
                assert_eq!(
                    total.round_dp(12),
                    (price * qty).round_dp(12),
                    "row {row:?}"
                );
            }
        }
    }

    #[test]
    fn should_leave_no_stale_derived_value_after_a_stalled_repair_rollback() {
        // Characterisation: the per-round rollback snapshots the *whole* row,
        // so a stalled round must also undo whatever `derive` wrote on top of
        // the rewrites. Storing only the `set` cells would leave those rows
        // with `double == 14` while `amount` is back to its original value.
        let mut models = binary_model(&["A", "B"], &[0.5, 0.5]);
        {
            let model = models.get_mut("t").unwrap();
            model.columns.insert(
                "double".to_string(),
                numerical_model("t", "double", 0.0, 1.0).columns["double"].clone(),
            );
            model.copula.column_order = vec![
                "status".to_string(),
                "amount".to_string(),
                "double".to_string(),
            ];
            model.copula.correlation = vec![
                vec![1.0, 0.0, 0.0],
                vec![0.0, 1.0, 0.0],
                vec![0.0, 0.0, 1.0],
            ];
        }
        let clean = generate(
            &models,
            &SynthRules {
                version: "1".to_string(),
                tables: vec![single_rule("t", vec![])],
            },
            &config(&["t"], 400),
        )
        .unwrap();

        let mut table = single_rule("t", vec![]);
        table.derive.push(crate::synth::rules::DeriveRule {
            column: "double".to_string(),
            expr: "amount * 2".to_string(),
        });
        table.branches.push(crate::synth::rules::BranchRule {
            id: "paid".to_string(),
            predicate: "status == 'A'".to_string(),
            target_ratio: 0.9,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("amount".to_string(), "7".to_string())]),
                linked_derive_recompute: true,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let repaired = generate(&models, &rules, &config(&["t"], 400)).unwrap();
        assert_ne!(
            repaired.branches[0].status,
            CoverageStatus::Pass,
            "the predicate cannot move, so the branch must not pass"
        );
        let clean_amounts: Vec<String> = clean.tables["t"]
            .iter()
            .map(|row| row[1].to_string())
            .collect();
        let repaired_amounts: Vec<String> = repaired.tables["t"]
            .iter()
            .map(|row| row[1].to_string())
            .collect();
        assert_eq!(
            clean_amounts, repaired_amounts,
            "stalled repair must leave the written column untouched"
        );
        for row in &repaired.tables["t"] {
            let amount = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let double = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                double.round_dp(12),
                (amount * rust_decimal::Decimal::TWO).round_dp(12),
                "a rolled-back row must not keep a stale derived value: {row:?}"
            );
        }
    }

    #[test]
    fn should_not_let_a_later_branch_undo_an_earlier_branch_in_the_same_round() {
        // Two branches flip the same column to different literals. A candidate
        // list rebuilt after the sibling wrote still sees the sibling's rows as
        // non-matching, so the later branch can steal them; the loop then
        // oscillates and only the last declared branch reaches its target.
        // The 80% `C` rows are what makes one round enough here: the two
        // branches draw from a pool neither of them covers yet.
        // `should_convert_surplus_from_an_over_target_sibling_branch` is the
        // complementary case, where no such pool exists.
        let models = binary_model(&["A", "B", "C"], &[0.1, 0.1, 0.8]);
        let mut table = single_rule("t", vec![]);
        for (id, predicate) in [("a", "status == 'A'"), ("b", "status == 'B'")] {
            table.branches.push(crate::synth::rules::BranchRule {
                id: id.to_string(),
                predicate: predicate.to_string(),
                target_ratio: if id == "a" { 0.3 } else { 0.7 },
                tolerance: Some(0.02),
                repair: crate::synth::rules::BranchRepair {
                    set: std::collections::BTreeMap::from([(
                        "status".to_string(),
                        if id == "a" { "A" } else { "B" }.to_string(),
                    )]),
                    linked_derive_recompute: false,
                },
            });
        }
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 500)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let a = rows.iter().filter(|row| row[0] == "A").count() as f64 / rows.len() as f64;
        let b = rows.iter().filter(|row| row[0] == "B").count() as f64 / rows.len() as f64;
        assert!(
            (a - 0.3).abs() <= 0.02,
            "first branch must keep its 30%: got {a} ({:?})",
            data.branches
        );
        assert!(
            (b - 0.7).abs() <= 0.02,
            "second branch must reach its 70%: got {b} ({:?})",
            data.branches
        );
        assert_eq!(
            data.branches[0].rounds, 1,
            "one round is enough when the branches stop fighting: {:?}",
            data.branches
        );
        for outcome in &data.branches {
            assert_eq!(
                outcome.status,
                CoverageStatus::Pass,
                "every branch must pass: {outcome:?}"
            );
        }
    }

    #[test]
    fn should_convert_surplus_from_an_over_target_sibling_branch() {
        // `status` is binary and both branches claim one value each, so every
        // row matches *some* predicate. Reserving every already-matching row
        // leaves both branches with an empty candidate list and the partition
        // freezes at the trained 10%/90%, even though 30%/70% only asks for the
        // second branch's surplus to be converted.
        let models = binary_model(&["A", "B"], &[0.1, 0.9]);
        let mut table = single_rule("t", vec![]);
        for (id, predicate, target, literal) in [
            ("a", "status == 'A'", 0.3, "A"),
            ("b", "status == 'B'", 0.7, "B"),
        ] {
            table.branches.push(crate::synth::rules::BranchRule {
                id: id.to_string(),
                predicate: predicate.to_string(),
                target_ratio: target,
                tolerance: Some(0.02),
                repair: crate::synth::rules::BranchRepair {
                    set: std::collections::BTreeMap::from([(
                        "status".to_string(),
                        literal.to_string(),
                    )]),
                    linked_derive_recompute: false,
                },
            });
        }
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 500)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let a = rows.iter().filter(|row| row[0] == "A").count() as f64 / rows.len() as f64;
        let b = rows.iter().filter(|row| row[0] == "B").count() as f64 / rows.len() as f64;
        assert!(
            (a - 0.3).abs() <= 0.02,
            "the under-target branch must reach 30%: got {a} ({:?})",
            data.branches
        );
        assert!(
            (b - 0.7).abs() <= 0.02,
            "the over-target branch must give up its surplus: got {b} ({:?})",
            data.branches
        );
        assert_eq!(
            data.branches[0].rounds, 1,
            "converting surplus is one round of work: {:?}",
            data.branches
        );
        for outcome in &data.branches {
            assert_eq!(
                outcome.status,
                CoverageStatus::Pass,
                "every branch must pass: {outcome:?}"
            );
        }
    }

    #[test]
    fn should_stack_two_branches_that_write_different_columns() {
        // The two predicates read and write disjoint columns, so the same row
        // can satisfy both. Treating every sibling match as untouchable (or
        // every row a sibling wrote this round as claimed) caps the second
        // branch at whatever rows the first branch did not use.
        let models = binary_model(&["A", "B"], &[0.2, 0.8]);
        let mut table = single_rule("t", vec![]);
        table.branches.push(crate::synth::rules::BranchRule {
            id: "a".to_string(),
            predicate: "status == 'A'".to_string(),
            target_ratio: 0.9,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("status".to_string(), "A".to_string())]),
                linked_derive_recompute: false,
            },
        });
        table.branches.push(crate::synth::rules::BranchRule {
            id: "seven".to_string(),
            predicate: "amount == 7".to_string(),
            target_ratio: 0.5,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("amount".to_string(), "7".to_string())]),
                linked_derive_recompute: false,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 500)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let a = rows.iter().filter(|row| row[0] == "A").count() as f64 / rows.len() as f64;
        let seven = rows
            .iter()
            .filter(|row| row[1].as_f64() == Some(7.0))
            .count() as f64
            / rows.len() as f64;
        assert!(
            (a - 0.9).abs() <= 0.02,
            "first branch must reach 90%: got {a} ({:?})",
            data.branches
        );
        assert!(
            (seven - 0.5).abs() <= 0.02,
            "the second branch must also reach 50% on the rows the first just wrote: got {seven} ({:?})",
            data.branches
        );
        for outcome in &data.branches {
            assert_eq!(
                outcome.status,
                CoverageStatus::Pass,
                "every branch must pass: {outcome:?}"
            );
        }
    }

    #[test]
    fn should_not_let_a_branch_destroy_coverage_that_runs_through_a_derived_column() {
        // `big` matches on the derived `double`, which is only refreshed at the
        // end of a round. Simulating a sibling's `set` without re-running
        // `derive` leaves the stale `double` on the clone, so `killed` writing
        // `amount = 0` looks harmless while it actually wipes out matches
        // `big` has not finished collecting.
        let models = derived_amount_model();
        let (baseline, deficit) = derived_baseline(&models);
        let data = generate(&models, &derived_branch_rules(false), &config(&["t"], 600)).unwrap();
        assert_derived_repair(&data, baseline, deficit);
    }

    #[test]
    fn should_not_let_a_sibling_clobber_rows_written_for_a_derived_predicate() {
        // Same fixture, reversed declaration order: `big` writes `amount = 7.5`
        // first, and those rows only match `double > 3` once `derive` runs.
        // Judging the clone without re-deriving makes them look unconverted, so
        // `killed` would rewrite the very cells `big` just wrote and send it
        // back for another round.
        let models = derived_amount_model();
        let (baseline, deficit) = derived_baseline(&models);
        let data = generate(&models, &derived_branch_rules(true), &config(&["t"], 600)).unwrap();
        assert_derived_repair(&data, baseline, deficit);
    }

    /// `derive: double = amount * 2` plus a branch on the derived column
    /// (`big`) and one rewriting its source (`killed`), declared in the given
    /// order.
    fn derived_branch_rules(derived_first: bool) -> SynthRules {
        derived_branch_rules_with(derived_first, 0.6, 0.3)
    }

    fn derived_branch_rules_with(
        derived_first: bool,
        big_target: f64,
        killed_target: f64,
    ) -> SynthRules {
        let mut table = single_rule("t", vec![]);
        table.derive.push(derive_double_rule());
        table.branches = vec![
            derived_test_branch("killed", "amount == 0", killed_target, "amount", "0"),
            derived_test_branch("big", "double > 3", big_target, "amount", "7.5"),
        ];
        if derived_first {
            table.branches.reverse();
        }
        SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        }
    }

    fn derived_test_branch(
        id: &str,
        predicate: &str,
        target: f64,
        column: &str,
        literal: &str,
    ) -> crate::synth::rules::BranchRule {
        crate::synth::rules::BranchRule {
            id: id.to_string(),
            predicate: predicate.to_string(),
            target_ratio: target,
            tolerance: Some(0.02),
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([(column.to_string(), literal.to_string())]),
                linked_derive_recompute: true,
            },
        }
    }

    fn derive_double_rule() -> crate::synth::rules::DeriveRule {
        crate::synth::rules::DeriveRule {
            column: "double".to_string(),
            expr: "amount * 2".to_string(),
        }
    }

    /// Rows matching `double > 3` in a branch-free run (same seed), and how many
    /// rows `big` is short of its 60% target.
    fn derived_baseline(models: &HashMap<String, TableModel>) -> (usize, usize) {
        let mut clean_table = single_rule("t", vec![]);
        clean_table.derive.push(derive_double_rule());
        let clean = generate(
            models,
            &SynthRules {
                version: "1".to_string(),
                tables: vec![clean_table],
            },
            &config(&["t"], 600),
        )
        .unwrap();
        let baseline = clean.tables["t"]
            .iter()
            .filter(|row| row[2].as_f64().is_some_and(|double| double > 3.0))
            .count();
        (baseline, (0.6 * 600f64).round() as usize - baseline)
    }

    fn assert_derived_repair(data: &GeneratedData, baseline: usize, deficit: usize) {
        let rows = data.tables.get("t").unwrap();
        let big = rows
            .iter()
            .filter(|row| row[2].as_f64().is_some_and(|double| double > 3.0))
            .count() as f64
            / rows.len() as f64;
        let killed = rows
            .iter()
            .filter(|row| row[1].as_f64() == Some(0.0))
            .count() as f64
            / rows.len() as f64;
        for row in rows {
            let amount = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let double = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                double.round_dp(12),
                (amount * rust_decimal::Decimal::TWO).round_dp(12),
                "derived column must stay consistent with its inputs"
            );
        }
        assert!(
            (big - 0.6).abs() <= 0.02,
            "the branch reading the derived column must keep its 60%: got {big} ({:?})",
            data.branches
        );
        assert!(
            (killed - 0.3).abs() <= 0.02,
            "the sibling must reach its 30% without eating those rows: got {killed} ({:?})",
            data.branches
        );
        for outcome in &data.branches {
            assert_eq!(
                outcome.status,
                CoverageStatus::Pass,
                "every branch must pass: {outcome:?}"
            );
        }
        let flips = |id: &str| {
            data.branches
                .iter()
                .find(|outcome| outcome.id == id)
                .unwrap()
                .flips
        };
        assert_eq!(
            flips("big"),
            deficit,
            "the derived branch must only add the rows it is short of, not redo \
             matches a sibling wiped out; baseline {baseline}, deficit {deficit}: {:?}",
            data.branches
        );
        assert_eq!(
            flips("killed"),
            180,
            "the source-rewriting branch must not have to repeat work: {:?}",
            data.branches
        );
        for outcome in &data.branches {
            assert_eq!(
                outcome.rounds, 1,
                "both branches must settle in one round: {:?}",
                data.branches
            );
        }
    }

    #[test]
    fn should_not_let_an_unreachable_branch_destroy_a_reachable_one() {
        // `killed` cannot reach 95% without rewriting rows `big` still needs,
        // so left unchecked it steals `big`'s matches every round until `big`
        // reports 5% coverage. Protecting an under-target sibling keeps the
        // achievable branch achievable; the impossible one is the one that
        // warns.
        let models = derived_amount_model();
        let rules = derived_branch_rules_with(true, 0.6, 0.95);
        let data = generate(&models, &rules, &config(&["t"], 600)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let big = rows
            .iter()
            .filter(|row| row[2].as_f64().is_some_and(|double| double > 3.0))
            .count() as f64
            / rows.len() as f64;
        for row in rows {
            let amount = rust_decimal::Decimal::from_f64_retain(row[1].as_f64().unwrap()).unwrap();
            let double = rust_decimal::Decimal::from_f64_retain(row[2].as_f64().unwrap()).unwrap();
            assert_eq!(
                double.round_dp(12),
                (amount * rust_decimal::Decimal::TWO).round_dp(12),
                "derived column must stay consistent with its inputs"
            );
        }
        let outcome = |id: &str| {
            data.branches
                .iter()
                .find(|outcome| outcome.id == id)
                .unwrap()
                .clone()
        };
        assert_eq!(
            outcome("big").status,
            CoverageStatus::Pass,
            "an unreachable sibling must not sink the reachable branch: {:?}",
            data.branches
        );
        assert!(
            (big - 0.6).abs() <= 0.02,
            "the reachable branch must keep its 60%: got {big} ({:?})",
            data.branches
        );
        assert_ne!(
            outcome("killed").status,
            CoverageStatus::Pass,
            "the impossible target must be reported, not quietly met: {:?}",
            data.branches
        );
    }

    /// `status` (A/B) plus a numeric `amount` centred on the boundary of
    /// `double > 3` for `double = amount * 2`, and the derived column itself.
    fn derived_amount_model() -> HashMap<String, TableModel> {
        let mut models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let model = models.get_mut("t").unwrap();
        model.columns.insert(
            "amount".to_string(),
            numerical_model("t", "amount", 1.5, 1.0).columns["amount"].clone(),
        );
        model.columns.insert(
            "double".to_string(),
            numerical_model("t", "double", 0.0, 1.0).columns["double"].clone(),
        );
        model.copula.column_order = vec![
            "status".to_string(),
            "amount".to_string(),
            "double".to_string(),
        ];
        model.copula.correlation = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0],
            vec![0.0, 0.0, 1.0],
        ];
        models
    }

    #[test]
    fn should_leave_no_writes_behind_when_a_repair_cannot_move_the_predicate() {
        // `set` writes `amount`, but the predicate only reads `status`, so no
        // round can ever move it. The values already written must be rolled
        // back: a branch that reports no progress must not still mutate data.
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let clean = generate(
            &models,
            &SynthRules {
                version: "1".to_string(),
                tables: vec![single_rule("t", vec![])],
            },
            &config(&["t"], 400),
        )
        .unwrap();
        let rules = branch_rules(0.8, Some(0.02), &[("amount", "1")]);
        let repaired = generate(&models, &rules, &config(&["t"], 400)).unwrap();

        let outcome = &repaired.branches[0];
        assert_ne!(outcome.status, CoverageStatus::Pass, "{outcome:?}");
        assert_eq!(
            outcome.flips, 0,
            "a repair that could not move the predicate must not report flips"
        );

        let clean_amounts: Vec<String> = clean.tables["t"]
            .iter()
            .map(|row| row[1].to_string())
            .collect();
        let repaired_amounts: Vec<String> = repaired.tables["t"]
            .iter()
            .map(|row| row[1].to_string())
            .collect();
        assert_eq!(
            clean_amounts, repaired_amounts,
            "stalled repair must leave the column untouched"
        );
    }

    #[test]
    fn should_report_a_branch_whose_repair_cannot_move_the_predicate() {
        // `set` writes `amount`, but the predicate only reads `status`.
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let rules = branch_rules(0.8, Some(0.02), &[("amount", "1")]);

        let data = generate(&models, &rules, &config(&["t"], 1000)).unwrap();
        let outcome = &data.branches[0];

        assert_ne!(outcome.status, CoverageStatus::Pass, "{outcome:?}");
        assert!(
            outcome.rounds < crate::synth::rules::MAX_REPAIR_ROUNDS,
            "the loop must stop as soon as a round makes no progress"
        );
    }

    #[test]
    fn should_fail_a_branch_that_needs_rows_it_cannot_write() {
        // Every row matches and the target is 0: `set` cannot un-match rows.
        let models = binary_model(&["A"], &[1.0]);
        let rules = branch_rules(0.0, None, &[("status", "A")]);

        let data = generate(&models, &rules, &config(&["t"], 200)).unwrap();
        let outcome = &data.branches[0];

        assert_eq!(outcome.status, CoverageStatus::Fail, "{outcome:?}");
        assert_eq!(outcome.flips, 0);
    }

    #[test]
    fn should_reject_branch_repair_on_a_fk_column() {
        let mut models = HashMap::new();
        models.insert(
            "parent".to_string(),
            numerical_model("parent", "id", 0.0, 1.0),
        );
        models.insert(
            "t".to_string(),
            binary_model(&["A", "B"], &[0.5, 0.5]).remove("t").unwrap(),
        );

        let mut table = single_rule(
            "t",
            vec![Relationship {
                pk: "amount".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        table.branches.push(crate::synth::rules::BranchRule {
            id: "paid".to_string(),
            predicate: "status == 'A'".to_string(),
            target_ratio: 0.8,
            tolerance: None,
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("amount".to_string(), "1".to_string())]),
                linked_derive_recompute: false,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("parent", vec![]), table],
        };

        let err = generate(&models, &rules, &config(&["parent", "t"], 50))
            .expect_err("repairing an FK column must fail");
        assert!(err.contains("amount"), "error must name the column: {err}");
        assert!(
            err.contains("referential integrity"),
            "error must explain why: {err}"
        );
    }

    #[test]
    fn should_fail_a_branch_whose_predicate_matches_no_row_type() {
        // `status` is a string column; comparing it to a number never
        // evaluates. Reporting 0% coverage here would hide a real mistake.
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let mut table = single_rule("t", vec![]);
        table.branches.push(crate::synth::rules::BranchRule {
            id: "paid".to_string(),
            predicate: "status == 1".to_string(),
            target_ratio: 0.8,
            tolerance: None,
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("status".to_string(), "A".to_string())]),
                linked_derive_recompute: false,
            },
        });
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let err = generate(&models, &rules, &config(&["t"], 50))
            .expect_err("an unevaluable predicate must fail");
        assert!(err.contains("paid"), "error must name the branch: {err}");
        assert!(
            err.contains("evaluated"),
            "error must explain the predicate could not run: {err}"
        );
    }

    // ─── values 分布校验（#76-C）────────────────────────────────────────

    fn value_pool_rules(weights: &[(&str, f64)]) -> SynthRules {
        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "status".to_string(),
            ColumnRule {
                values: Some(ValuePool::Weighted(
                    weights
                        .iter()
                        .map(|(value, weight)| (value.to_string(), *weight))
                        .collect(),
                )),
                ..Default::default()
            },
        );
        SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        }
    }

    #[test]
    fn should_report_value_pool_shares_close_to_the_declared_weights() {
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let rules = value_pool_rules(&[("A", 0.7), ("B", 0.3)]);

        let data = generate(&models, &rules, &config(&["t"], 5000)).unwrap();
        assert_eq!(data.value_pools.len(), 1, "one pool must be audited");
        let outcome = &data.value_pools[0];
        assert_eq!(outcome.column, "status");
        assert!(
            outcome.is_within_tolerance(),
            "a correct pool must not warn: {outcome:?}"
        );
        // The two shares must add up to the whole table.
        let total: f64 = outcome.actual.iter().map(|(_, share)| share).sum();
        assert!((total - 1.0).abs() < 1e-9, "shares summed to {total}");
    }

    #[test]
    fn should_flag_a_value_pool_whose_shares_miss_the_declared_weights() {
        // Exercises the real checker: the rows below hold a 50/50 split while
        // the pool declares 70/30, which is what a broken pool would look
        // like. The sampler cannot produce this by itself, so the audit is
        // the guard against a regression.
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let model = models.get("t").unwrap();
        let rules = value_pool_rules(&[("A", 0.7), ("B", 0.3)]);
        let rows: Vec<Vec<Value>> = (0..10)
            .map(|index| vec![Value::String(if index < 5 { "A" } else { "B" }.to_string())])
            .collect();

        let outcomes =
            check_value_pools(&rows, "t", &rules.tables[0], model, &["status".to_string()]);
        assert_eq!(outcomes.len(), 1);
        let outcome = &outcomes[0];
        assert!(
            (outcome.max_deviation - 0.2).abs() < 1e-12,
            "deviation was {}",
            outcome.max_deviation
        );
        assert!(outcome.declared[0].1 > outcome.actual[0].1);
        assert!(!outcome.is_within_tolerance());
    }

    #[test]
    fn should_audit_a_uniform_value_pool_against_equal_shares() {
        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "status".to_string(),
            ColumnRule {
                values: Some(ValuePool::Uniform(vec!["A".to_string(), "B".to_string()])),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);

        let data = generate(&models, &rules, &config(&["t"], 4000)).unwrap();
        let outcome = &data.value_pools[0];
        assert!((outcome.declared[0].1 - 0.5).abs() < 1e-12);
        assert!(outcome.is_within_tolerance(), "{outcome:?}");
    }

    #[test]
    fn should_audit_numeric_value_pools_by_typed_literal() {
        // A numeric pool key must be matched against the generated number,
        // not against its string form.
        let mut models = binary_model(&["A", "B"], &[0.5, 0.5]);
        models
            .get_mut("t")
            .unwrap()
            .columns
            .get_mut("amount")
            .unwrap()
            .logical_type = LogicalType::Numerical;
        let mut table = single_rule("t", vec![]);
        table.columns.insert(
            "amount".to_string(),
            ColumnRule {
                values: Some(ValuePool::Weighted(std::collections::BTreeMap::from([
                    ("1".to_string(), 0.8),
                    ("2".to_string(), 0.2),
                ]))),
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![table],
        };

        let data = generate(&models, &rules, &config(&["t"], 2000)).unwrap();
        let outcome = &data.value_pools[0];
        assert_eq!(outcome.column, "amount");
        assert!(
            outcome.is_within_tolerance(),
            "typed numeric pool must match: {outcome:?}"
        );
    }

    /// Parent `p(id)` referenced by `c(fk)`, plus a plain `x` column.
    fn parent_child_models() -> HashMap<String, TableModel> {
        let mut models = HashMap::new();
        models.insert("p".to_string(), numerical_model("p", "id", 0.0, 1.0));
        models.insert("c".to_string(), numerical_model("c", "fk", 0.0, 1.0));
        models
    }

    fn parent_child_rules(parent: TableRule) -> SynthRules {
        SynthRules {
            version: "1".to_string(),
            tables: vec![
                parent,
                single_rule(
                    "c",
                    vec![Relationship {
                        pk: "fk".to_string(),
                        references: vec!["p.id".to_string()],
                        pool_strategy: PoolStrategy::Projection { unique: false },
                        null_label: "null".to_string(),
                        cardinality: Default::default(),
                        derive: Vec::new(),
                    }],
                ),
            ],
        }
    }

    #[test]
    fn should_reject_derive_on_a_referenced_parent_key_at_generate_time() {
        // `run_generate` calls `validate`, but the generator keeps its own
        // guard so a direct `generate` call cannot duplicate a parent key.
        let models = parent_child_models();
        let mut parent = single_rule("p", vec![]);
        parent.derive.push(crate::synth::rules::DeriveRule {
            column: "id".to_string(),
            expr: "id * 0".to_string(),
        });
        let rules = parent_child_rules(parent);

        let err = generate(&models, &rules, &config(&["p", "c"], 20))
            .expect_err("deriving a referenced parent key must fail");
        assert!(err.contains("p.id"), "error must name the key: {err}");
        assert!(
            err.contains("derive") || err.contains("derived"),
            "error must name the phase: {err}"
        );
    }

    #[test]
    fn should_reject_branch_repair_on_a_referenced_parent_key_at_generate_time() {
        let models = parent_child_models();
        let mut parent = single_rule("p", vec![]);
        parent.branches.push(crate::synth::rules::BranchRule {
            id: "pin".to_string(),
            predicate: "id > 0".to_string(),
            target_ratio: 0.9,
            tolerance: None,
            repair: crate::synth::rules::BranchRepair {
                set: std::collections::BTreeMap::from([("id".to_string(), "1".to_string())]),
                linked_derive_recompute: false,
            },
        });
        let rules = parent_child_rules(parent);

        let err = generate(&models, &rules, &config(&["p", "c"], 20))
            .expect_err("repairing a referenced parent key must fail");
        assert!(err.contains("id"), "error must name the column: {err}");
        assert!(
            err.contains("referenced"),
            "error must explain the reference: {err}"
        );
    }

    #[test]
    fn should_keep_output_byte_identical_without_branch_rules() {
        let models = binary_model(&["A", "B"], &[0.5, 0.5]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate(&models, &rules, &config(&["t"], 4)).unwrap();
        assert!(data.branches.is_empty());
        let rows = serde_json::to_string(data.tables.get("t").unwrap()).unwrap();
        assert_eq!(rows, "[[\"A\",-0.803943491589223],[\"B\",-0.19184861516094998],[\"A\",-0.8762332024966213],[\"B\",-1.4398776414381587]]");
    }

    #[test]
    fn should_keep_output_byte_identical_without_derive_rules() {
        let models = three_column_model(plain_total_model());
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate(&models, &rules, &config(&["t"], 3)).unwrap();
        let rows = serde_json::to_string(data.tables.get("t").unwrap()).unwrap();
        assert_eq!(rows, "[[-0.7745645303296556,0.1440950566134802,-0.8762332024966213],[1.0044406514899151,-0.803943491589223,-1.4398776414381587],[-2.1981105969970827,-0.19184861516094998,0.5787749357941152]]");
    }

    /// A single-column pk with fewer dictionary levels than requested rows is
    /// impossible to make unique (issue #82): `generate` must fail fast and
    /// name the column, not silently emit duplicate keys.
    #[test]
    fn should_reject_low_cardinality_primary_key_that_cannot_cover_rows() {
        let mut model = categorical_model("t", "id");
        model.pk = vec!["id".to_string()];
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let err = generate_unique_primary_keys(&models, &rules, &config(&["t"], 5))
            .expect_err("low-cardinality primary key must error");
        assert!(
            err.contains("primary key column 't.id'"),
            "error must name the primary key column: {err}"
        );
        assert!(err.contains('5'), "error must name the row count: {err}");
    }

    /// A numeric primary key with a bounded observed space still has to fill
    /// more rows on scale-up (issue #82): the surplus continues past the
    /// trained maximum instead of repeating keys or failing the run.
    #[test]
    fn should_extrapolate_numeric_primary_key_beyond_the_trained_maximum() {
        let mut model = int_key_model("t", "id", 0.0);
        let column = model.columns.get_mut("id").unwrap();
        column.rounding = Some(0);
        column.marginal = Marginal::Uniform(UniformParams {
            low: 0.0,
            high: 10.0,
        });
        column.min = Some(0.0);
        column.max = Some(10.0);
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate_unique_primary_keys(&models, &rules, &config(&["t"], 25)).unwrap();
        let rows = data.tables.get("t").unwrap();
        assert_eq!(rows.len(), 25);
        let distinct: std::collections::HashSet<String> =
            rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            25,
            "extrapolated primary keys must stay unique, got {} distinct of {}",
            distinct.len(),
            rows.len()
        );
        assert!(
            rows.iter()
                .any(|row| row[0].as_i64().is_some_and(|value| value > 10)),
            "the surplus keys must extend past the trained maximum"
        );
    }

    /// Superseded by issue #103 (was `should_keep_duplicate_primary_keys_…
    /// on_the_non_sql_path`, PR #85): the split existed because CSV/JSONL had
    /// no key constraint, but #98's `load` made every format a relational
    /// round-trip, so the plain generator now enforces uniqueness too. This
    /// test keeps pinning the former non-SQL model shape (uniform 0..=10 over
    /// 25 rows) and asserts the merged behavior: all keys unique, surplus
    /// extrapolated past the trained maximum — byte-for-byte the contract the
    /// SQL path already had under the same seed.
    #[test]
    fn should_enforce_uniqueness_on_the_former_non_sql_shape() {
        let mut model = int_key_model("t", "id", 0.0);
        let column = model.columns.get_mut("id").unwrap();
        column.rounding = Some(0);
        column.marginal = Marginal::Uniform(UniformParams {
            low: 0.0,
            high: 10.0,
        });
        column.min = Some(0.0);
        column.max = Some(10.0);
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate(&models, &rules, &config(&["t"], 25)).unwrap();
        let rows = data.tables.get("t").unwrap();
        let distinct: std::collections::HashSet<String> =
            rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            rows.len(),
            "every export format must produce loadable (unique) primary keys"
        );
        assert!(
            rows.iter()
                .any(|row| row[0].as_i64().is_some_and(|value| value > 10)),
            "keys beyond the 11 trained values must extrapolate, not wrap"
        );
        // The two entry points are aliases now: identical seeds must give
        // byte-identical rows.
        let legacy = generate_unique_primary_keys(&models, &rules, &config(&["t"], 25)).unwrap();
        assert_eq!(
            serde_json::to_string(rows).unwrap(),
            serde_json::to_string(legacy.tables.get("t").unwrap()).unwrap(),
            "generate and generate_unique_primary_keys must agree"
        );
    }

    /// `load` made every export format a relational round-trip format: a
    /// CSV/JSONL product reloads into the source table and hits the same
    /// `Duplicate entry` the SQL export already guards against (issue #103).
    /// The plain generator must therefore enforce `model.pk` uniqueness too,
    /// with the same redraw/extrapolate contract as the former SQL-only path.
    #[test]
    fn should_enforce_primary_key_uniqueness_on_every_format() {
        let mut model = int_key_model("t", "id", 0.0);
        let column = model.columns.get_mut("id").unwrap();
        column.rounding = Some(0);
        column.marginal = Marginal::Uniform(UniformParams {
            low: 0.0,
            high: 10.0,
        });
        column.min = Some(0.0);
        column.max = Some(10.0);
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate(&models, &rules, &config(&["t"], 25)).unwrap();
        let rows = data.tables.get("t").unwrap();
        assert_eq!(rows.len(), 25);
        let distinct: std::collections::HashSet<String> =
            rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            25,
            "the plain generator must not repeat primary keys (issue #103)"
        );
        assert!(
            rows.iter()
                .any(|row| row[0].as_i64().is_some_and(|value| value > 10)),
            "surplus keys must extrapolate past the trained maximum, matching the SQL path"
        );
    }

    /// Composite primary key members may repeat individually; only the tuple
    /// must be unique. `a` has two levels over six rows, so a per-column rule
    /// would fail even though the tuple space is large enough.
    #[test]
    fn should_enforce_composite_primary_key_tuple_uniqueness() {
        let mut columns = HashMap::new();
        columns.insert(
            "a".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["x".to_string(), "y".to_string()],
                    weights: vec![0.5, 0.5],
                }),
                ..Default::default()
            },
        );
        columns.insert(
            "b".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["1", "2", "3", "4", "5"]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                    weights: vec![0.2; 5],
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["a".to_string(), "b".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["a".to_string(), "b".to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let data = generate_unique_primary_keys(&models, &rules, &config(&["t"], 6)).unwrap();
        let rows = data.tables.get("t").unwrap();
        assert_eq!(rows.len(), 6);
        let tuples: std::collections::HashSet<String> = rows
            .iter()
            .map(|row| format!("{}\u{1f}{}", row[0], row[1]))
            .collect();
        assert_eq!(
            tuples.len(),
            6,
            "composite primary key tuples must be unique, got {} distinct of {}",
            tuples.len(),
            rows.len()
        );
        let first_distinct: std::collections::HashSet<String> =
            rows.iter().map(|row| row[0].to_string()).collect();
        assert!(
            first_distinct.len() < rows.len(),
            "a composite member is allowed to repeat (proves tuple-level, not per-column, uniqueness)"
        );
    }

    /// A composite pk whose members cannot cover the row count must fail fast.
    #[test]
    fn should_reject_composite_primary_key_that_cannot_cover_rows() {
        let mut columns = HashMap::new();
        columns.insert(
            "a".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["only".to_string()],
                    weights: vec![1.0],
                }),
                ..Default::default()
            },
        );
        columns.insert(
            "b".to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["only".to_string()],
                    weights: vec![1.0],
                }),
                ..Default::default()
            },
        );
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["a".to_string(), "b".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["a".to_string(), "b".to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };

        let err = generate_unique_primary_keys(&models, &rules, &config(&["t"], 3))
            .expect_err("impossible composite primary key must error");
        assert!(
            err.contains("composite primary key"),
            "error must mention the composite primary key: {err}"
        );
    }

    fn cardinality_child_model(table: &str, column: &str, dist: CardinalityDist) -> TableModel {
        let mut model = int_key_model(table, column, 0.0);
        model.fk_cardinality.insert(column.to_string(), dist);
        model
    }

    fn modeled_rule(pk: &str, parent: &str, unique: bool) -> TableRule {
        single_rule(
            "child",
            vec![Relationship {
                pk: pk.to_string(),
                references: vec![format!("{}.id", parent)],
                pool_strategy: PoolStrategy::Projection { unique },
                cardinality: CardinalityMode::Modeled,
                null_label: "null".to_string(),
                derive: Vec::new(),
            }],
        )
    }

    /// AC1: the generated per-parent child counts follow the learned
    /// distribution (shape, zero share and mean).
    #[test]
    fn should_reproduce_modeled_cardinality_shape() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.3), (2, 0.2)]),
            null_share: 0.0,
        };
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                cardinality_child_model("child", "parent_id", dist),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(100);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, modeled_rule("parent_id", "parent", false)],
        };

        let data = generate(&models, &rules, &config(&["parent", "child"], 100)).unwrap();
        let child_rows = data.tables.get("child").unwrap();
        let parent_rows = data.tables.get("parent").unwrap();
        assert_eq!(parent_rows.len(), 100);

        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for row in child_rows {
            *counts.entry(row[0].to_string()).or_insert(0) += 1;
        }
        let zero = parent_rows.len() - counts.len();
        let with = |want: usize| {
            counts.values().filter(|c| **c == want).count() + if want == 0 { zero } else { 0 }
        };
        let share = |want: usize| with(want) as f64 / parent_rows.len() as f64;
        let average = child_rows.len() as f64 / parent_rows.len() as f64;

        assert!(
            (0.4..=1.0).contains(&average),
            "average children per parent {average} outside [0.4, 1.0]"
        );
        assert!(
            (0.4..=0.6).contains(&share(0)),
            "zero-children share {} outside [0.4, 0.6]",
            share(0)
        );
        assert!((share(0) - 0.5).abs() < 0.1, "0 bucket {} vs 0.5", share(0));
        assert!((share(1) - 0.3).abs() < 0.1, "1 bucket {} vs 0.3", share(1));
        assert!((share(2) - 0.2).abs() < 0.1, "2 bucket {} vs 0.2", share(2));
    }

    /// AC3: a modeled 1:1 relationship cannot give a parent more than one
    /// child, even when the learned distribution has larger counts.
    #[test]
    fn should_clamp_modeled_cardinality_to_one_for_unique_relationships() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.3), (2, 0.2)]),
            null_share: 0.0,
        };
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                cardinality_child_model("child", "parent_id", dist),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(60);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, modeled_rule("parent_id", "parent", true)],
        };

        let data = generate(&models, &rules, &config(&["parent", "child"], 60)).unwrap();
        let child_rows = data.tables.get("child").unwrap();
        let distinct: std::collections::HashSet<String> =
            child_rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            child_rows.len(),
            "a 1:1 modeled relationship must reference each parent at most once"
        );
        assert!(child_rows.len() <= 60);
    }

    /// AC2: without `cardinality: modeled` the row count stays exactly
    /// `--rows`, whatever the model learned.
    #[test]
    fn should_keep_exact_rows_when_cardinality_is_not_modeled() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 1.0)]),
            null_share: 0.0,
        };
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                cardinality_child_model("child", "parent_id", dist),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(20);
        let mut child = single_rule(
            "child",
            vec![Relationship {
                pk: "parent_id".to_string(),
                references: vec!["parent.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                cardinality: CardinalityMode::ExactRows,
                null_label: "null".to_string(),
                derive: Vec::new(),
            }],
        );
        child.rows = Some(37);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, child],
        };

        let data = generate(&models, &rules, &GeneratorConfig::default()).unwrap();
        assert_eq!(data.tables.get("parent").unwrap().len(), 20);
        assert_eq!(data.tables.get("child").unwrap().len(), 37);
    }

    /// PR #120 review r7 bug: the generation-time `unique` modeled path
    /// silently clamps every parent's sampled child count to at most one.
    /// Issue #89/#72 AC3 requires a warning when data contradicts the 1:1
    /// promise, and the warning must fire for *any* `unique: true`
    /// relationship — the child FK need not be the child's primary key
    /// (the old train-side check only looked at `model.pk`, which missed
    /// exactly this case). The text must say the fan-out is *truncated*,
    /// not rejected.
    #[test]
    fn unique_truncation_warning_fires_for_a_non_pk_unique_relationship_with_fanout_above_one() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.3), (2, 0.2)]),
            null_share: 0.0,
        };
        let warning = unique_truncation_warning("child", "parent_id", &dist);
        let warning =
            warning.expect("a unique relationship fed a fan-out > 1 distribution must warn");
        assert!(
            warning.contains("'child'")
                && warning.contains("'parent_id'")
                && warning.contains("truncated"),
            "warning must name the relationship and say truncated, got: {warning}"
        );
        // Control: a true 1:1-shaped distribution never warns.
        let one_to_one = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.5)]),
            null_share: 0.0,
        };
        assert!(unique_truncation_warning("child", "parent_id", &one_to_one).is_none());
    }

    /// End to end: generating a `unique: true` modeled relationship from a
    /// fan-out > 1 distribution must emit the warning (to stderr) while
    /// still clamping rows to the 1:1 shape. This locks the wiring into
    /// the modeled-cardinality branch, not just the helper.
    #[test]
    fn generate_warns_when_unique_modeled_cardinality_truncates_fanout() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.3), (2, 0.2)]),
            null_share: 0.0,
        };
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                cardinality_child_model("child", "parent_id", dist),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(60);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, modeled_rule("parent_id", "parent", true)],
        };

        let data = generate(&models, &rules, &config(&["parent", "child"], 60)).unwrap();
        let child_rows = data.tables.get("child").unwrap();
        let distinct: std::collections::HashSet<String> =
            child_rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(
            distinct.len(),
            child_rows.len(),
            "clamping itself must keep the 1:1 shape"
        );
        let warnings = &data.warnings;
        assert_eq!(
            warnings.len(),
            1,
            "exactly one truncation warning must be emitted, got: {warnings:?}"
        );
        let warning = &warnings[0];
        assert!(
            warning.contains("'child'")
                && warning.contains("'parent_id'")
                && warning.contains("truncated"),
            "warning must name the relationship and say truncated, got: {warning}"
        );
    }

    /// A modeled relationship without a learned distribution must fail loudly,
    /// not silently fall back to the fixed row count.
    #[test]
    fn should_error_when_modeled_cardinality_has_no_learned_distribution() {
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                int_key_model("child", "parent_id", 0.0),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(10);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, modeled_rule("parent_id", "parent", false)],
        };

        let err = generate(&models, &rules, &config(&["parent", "child"], 10))
            .expect_err("missing learned distribution must error");
        assert!(
            err.contains("learned distribution"),
            "error must explain the missing distribution: {err}"
        );
    }

    fn pii_model(table: &str, column: &str, provider: PiiProvider, levels: usize) -> TableModel {
        let mut columns = HashMap::new();
        columns.insert(
            "id".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                marginal: Marginal::Normal(NormalParams {
                    loc: 0.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        );
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Categorical,
                marginal: Marginal::Categorical(CategoricalParams {
                    values: (0..levels).map(|i| format!("__pii_level_{i}")).collect(),
                    weights: vec![1.0 / levels as f64; levels],
                }),
                pii: Some(provider),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![],
            columns,
            copula: CopulaInfo {
                column_order: vec!["id".to_string(), column.to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    /// Issue #95: a model carrying `pii_phone_style: cn_mobile` must fill the
    /// phone column in the CN format with the trained prefix, without touching
    /// non-phone PII columns.
    #[test]
    fn should_generate_cn_phones_from_a_stored_style_hint() {
        let mut model = pii_model("t", "phone", PiiProvider::Phone, 4);
        model.columns.get_mut("phone").unwrap().pii_phone_style =
            Some(crate::synth::pii::PhoneStyle::CnMobile { prefix: [1, 3, 8] });
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 80)]),
            seed: Some(9),
            enforce_min_max_values: true,
        };

        let out = generate(&models, &rules, &config).unwrap();
        let rows = out.tables.get("t").unwrap();
        assert_eq!(rows.len(), 80);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for row in rows {
            let value = row[1].as_str().expect("phone value must be a string");
            assert!(
                value.starts_with("+86-138-"),
                "expected CN format with the trained prefix, got {value:?}"
            );
            assert!(PiiProvider::Phone.matches_format(value));
            seen.insert(value.to_string());
        }
        assert!(
            seen.len() > 40,
            "tails must vary, got {} distinct",
            seen.len()
        );
    }

    /// Issue #95: a model without a style hint keeps the legacy `+1` template.
    #[test]
    fn should_keep_us_template_when_no_style_hint_is_stored() {
        let models = HashMap::from([(
            "t".to_string(),
            pii_model("t", "phone", PiiProvider::Phone, 4),
        )]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 40)]),
            seed: Some(9),
            enforce_min_max_values: true,
        };

        let out = generate(&models, &rules, &config).unwrap();
        for row in out.tables.get("t").unwrap() {
            let value = row[1].as_str().expect("phone value must be a string");
            assert!(
                value.starts_with("+1-"),
                "legacy model must keep the US template, got {value:?}"
            );
        }
    }

    /// AC1/AC2: a PII column is filled with format-valid fakes, never with the
    /// placeholder dictionary values, and the run is deterministic by seed.
    #[test]
    fn should_fill_pii_columns_with_format_valid_fakes() {
        for (provider, column) in [
            (PiiProvider::Email, "email"),
            (PiiProvider::Phone, "phone"),
            (PiiProvider::Name, "full_name"),
            (PiiProvider::IdCard, "id_card"),
        ] {
            let models = HashMap::from([("t".to_string(), pii_model("t", column, provider, 4))]);
            let rules = SynthRules {
                version: "1".to_string(),
                tables: vec![single_rule("t", vec![])],
            };
            let config = GeneratorConfig {
                rows_per_table: HashMap::from([("t".to_string(), 60)]),
                seed: Some(11),
                enforce_min_max_values: true,
            };

            let first = generate(&models, &rules, &config).unwrap();
            let second = generate(&models, &rules, &config).unwrap();
            let rows = first.tables.get("t").unwrap();
            let again = second.tables.get("t").unwrap();
            assert_eq!(rows.len(), 60);
            for row in rows {
                let value = row[1].as_str().expect("PII value must be a string");
                assert!(
                    provider.matches_format(value),
                    "{provider:?} produced invalid value {value:?}"
                );
                assert!(
                    !value.starts_with("__pii_level_"),
                    "placeholder dictionary value leaked: {value}"
                );
            }
            assert_eq!(rows, again, "same seed must reproduce the same fakes");
        }
    }

    /// AC3: with `stable_mapping`, equal training levels map to equal fakes.
    #[test]
    fn should_map_equal_levels_to_equal_fakes_when_stable_mapping_is_set() {
        let models = HashMap::from([(
            "t".to_string(),
            pii_model("t", "email", PiiProvider::Email, 3),
        )]);
        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "email".to_string(),
            ColumnRule {
                pii_stable_mapping: true,
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 200)]),
            seed: Some(5),
            enforce_min_max_values: true,
        };

        let data = generate(&models, &rules, &config).unwrap();
        let rows = data.tables.get("t").unwrap();
        let distinct: std::collections::HashSet<&str> =
            rows.iter().filter_map(|row| row[1].as_str()).collect();
        assert!(
            (1..=3).contains(&distinct.len()),
            "stable mapping must reuse at most one fake per level, got {}",
            distinct.len()
        );
    }

    /// `pii_unique` never repeats a fake value.
    #[test]
    fn should_keep_pii_values_unique_when_requested() {
        let models = HashMap::from([(
            "t".to_string(),
            pii_model("t", "email", PiiProvider::Email, 4),
        )]);
        let mut rule = single_rule("t", vec![]);
        rule.columns.insert(
            "email".to_string(),
            ColumnRule {
                pii_unique: true,
                ..Default::default()
            },
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![rule],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 120)]),
            seed: Some(9),
            enforce_min_max_values: true,
        };

        let data = generate(&models, &rules, &config).unwrap();
        let distinct: std::collections::HashSet<&str> = data
            .tables
            .get("t")
            .unwrap()
            .iter()
            .filter_map(|row| row[1].as_str())
            .collect();
        assert_eq!(distinct.len(), 120, "unique PII values must not repeat");
    }

    /// AC5 regression: anonymizing one column leaves the others identical.
    #[test]
    fn should_leave_other_columns_identical_when_a_pii_column_is_added() {
        let plain = HashMap::from([(
            "t".to_string(),
            pii_model("t", "email", PiiProvider::Email, 4),
        )]);
        let mut without_pii = pii_model("t", "email", PiiProvider::Email, 4);
        without_pii.columns.get_mut("email").unwrap().pii = None;
        let with_plain = HashMap::from([("t".to_string(), without_pii)]);

        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 25)]),
            seed: Some(3),
            enforce_min_max_values: true,
        };

        let masked = generate(&plain, &rules, &config).unwrap();
        let raw = generate(&with_plain, &rules, &config).unwrap();
        let ids_masked: Vec<&Value> = masked.tables["t"].iter().map(|row| &row[0]).collect();
        let ids_raw: Vec<&Value> = raw.tables["t"].iter().map(|row| &row[0]).collect();
        assert_eq!(
            ids_masked, ids_raw,
            "a PII column must not move other columns"
        );
    }

    fn date_only_model(table: &str, column: &str, start_epoch: i64, days: i64) -> TableModel {
        let min = start_epoch as f64;
        let max = (start_epoch + days * 86_400) as f64;
        let mut columns = HashMap::new();
        columns.insert(
            column.to_string(),
            ColumnModel {
                logical_type: LogicalType::Datetime,
                datetime_epoch: Some(true),
                datetime_format: Some("%Y-%m-%d".to_string()),
                min: Some(min),
                max: Some(max),
                marginal: Marginal::Uniform(UniformParams {
                    low: min,
                    high: max,
                }),
                ..Default::default()
            },
        );
        TableModel {
            version: 1,
            table: table.to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec![column.to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec![column.to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        }
    }

    /// A PII primary key must still be unique on the SQL path, redrawn through
    /// its provider (the stored marginal is only a placeholder).
    #[test]
    fn should_keep_a_pii_primary_key_unique_on_the_sql_path() {
        let base = pii_model("t", "email", PiiProvider::Email, 4);
        let mut model = base;
        model.pk = vec!["email".to_string()];
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 80)]),
            seed: Some(13),
            enforce_min_max_values: true,
        };

        let data = generate_unique_primary_keys(&models, &rules, &config).unwrap();
        let emails: Vec<&str> = data.tables["t"]
            .iter()
            .filter_map(|row| row[1].as_str())
            .collect();
        let distinct: std::collections::HashSet<&str> = emails.iter().copied().collect();
        assert_eq!(distinct.len(), 80, "PII primary keys must be unique");
        assert!(emails
            .iter()
            .all(|value| PiiProvider::Email.matches_format(value)));
        assert!(!emails.iter().any(|value| value.starts_with("__pii_level_")));
    }

    /// A date-only pk must scale up by whole days, not by seconds that render
    /// to the same date.
    #[test]
    fn should_extrapolate_a_date_only_primary_key_by_days() {
        let models = HashMap::from([(
            "t".to_string(),
            date_only_model("t", "day", 1_700_000_000, 2),
        )]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 10)]),
            seed: Some(21),
            enforce_min_max_values: true,
        };

        let data = generate_unique_primary_keys(&models, &rules, &config).unwrap();
        let days: Vec<String> = data.tables["t"]
            .iter()
            .filter_map(|row| row[0].as_str().map(str::to_string))
            .collect();
        let distinct: std::collections::HashSet<&String> = days.iter().collect();
        assert_eq!(distinct.len(), 10, "10 rows need 10 distinct dates");
        for day in &days {
            assert_eq!(day.len(), 10, "date-only format expected, got {day}");
            assert!(day.chars().nth(4) == Some('-') && day.chars().nth(7) == Some('-'));
        }
    }

    /// A composite numeric pk must extend its numeric side when the tuple space
    /// is exhausted, instead of failing after 10k redraws.
    #[test]
    fn should_extrapolate_a_composite_numeric_primary_key() {
        let mut columns = HashMap::new();
        for name in ["a", "b"] {
            columns.insert(
                name.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    rounding: Some(0),
                    min: Some(0.0),
                    max: Some(4.0),
                    marginal: Marginal::Uniform(UniformParams {
                        low: 0.0,
                        high: 4.0,
                    }),
                    ..Default::default()
                },
            );
        }
        let model = TableModel {
            version: 1,
            table: "t".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["a".to_string(), "b".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["a".to_string(), "b".to_string()],
                correlation: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let models = HashMap::from([("t".to_string(), model)]);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![single_rule("t", vec![])],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("t".to_string(), 40)]),
            seed: Some(4),
            enforce_min_max_values: true,
        };

        let data = generate_unique_primary_keys(&models, &rules, &config).unwrap();
        let tuples: std::collections::HashSet<String> = data.tables["t"]
            .iter()
            .map(|row| format!("{}|{}", row[0], row[1]))
            .collect();
        assert_eq!(tuples.len(), 40, "the numeric side must extend past 5x5");
    }

    /// Stable mapping plus `unique` must not silently emit a duplicate when a
    /// level's retry space is exhausted.
    #[test]
    fn should_error_instead_of_duplicating_a_stable_unique_pii_value() {
        let mut plan = PiiPlan {
            provider: PiiProvider::Email,
            style: crate::synth::pii::PhoneStyle::UsDefault,
            stable: true,
            unique: true,
            rng: rand::rngs::StdRng::seed_from_u64(1),
            levels: HashMap::new(),
            seen: std::collections::HashSet::new(),
        };
        let seed = 123u64;
        // Poison every candidate the stable retry can produce for level 7.
        for attempt in 0..64u64 {
            let attempt_seed = seed
                ^ 7u64.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ attempt.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let mut level_rng = rand::rngs::StdRng::seed_from_u64(attempt_seed);
            plan.seen.insert(crate::synth::pii::generate_value(
                PiiProvider::Email,
                &mut level_rng,
            ));
        }
        assert!(
            plan.value(Some(7), seed).is_err(),
            "exhausted stable+unique space must error, not duplicate"
        );
    }

    /// Stable mapping plus `unique` over many levels stays distinct and OK.
    #[test]
    fn should_keep_stable_unique_values_distinct() {
        let mut plan = PiiPlan {
            provider: PiiProvider::Name,
            style: crate::synth::pii::PhoneStyle::UsDefault,
            stable: true,
            unique: true,
            rng: rand::rngs::StdRng::seed_from_u64(2),
            levels: HashMap::new(),
            seen: std::collections::HashSet::new(),
        };
        let mut values = std::collections::HashSet::new();
        for level in 0..200 {
            let value = plan
                .value(Some(level), 999)
                .unwrap_or_else(|e| panic!("level {level}: {e}"));
            assert!(
                values.insert(value.clone()),
                "duplicate stable value {value}"
            );
        }
    }
    /// Modeled assignments must not leave each parent's children in contiguous
    /// rows: that block structure would leak into the copula-sampled columns.
    #[test]
    fn should_not_emit_modeled_children_in_parent_blocks() {
        let dist = CardinalityDist {
            counts: BTreeMap::from([(0, 0.5), (1, 0.3), (2, 0.2)]),
            null_share: 0.0,
        };
        let models = HashMap::from([
            ("parent".to_string(), int_key_model("parent", "id", 1_000.0)),
            (
                "child".to_string(),
                cardinality_child_model("child", "parent_id", dist),
            ),
        ]);
        let mut parent = single_rule("parent", vec![]);
        parent.rows = Some(100);
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent, modeled_rule("parent_id", "parent", false)],
        };

        let data = generate(&models, &rules, &config(&["parent", "child"], 100)).unwrap();
        let rows = data.tables.get("child").unwrap();
        let keys: Vec<String> = rows.iter().map(|row| row[0].to_string()).collect();
        let distinct: std::collections::HashSet<&String> = keys.iter().collect();
        let transitions = keys.windows(2).filter(|pair| pair[0] != pair[1]).count();
        assert!(
            transitions > distinct.len(),
            "block layout would give at most {} transitions, got {transitions}",
            distinct.len() - 1
        );
    }
    /// A natural-key PII parent (email PK) referenced by a child: the parent
    /// key must be redrawn through the provider and stay unique, so the child
    /// still references real parent keys.
    #[test]
    fn should_keep_a_pii_natural_key_unique_and_referenceable() {
        let mut parent = pii_model("parent", "email", PiiProvider::Email, 3);
        parent.pk = vec!["email".to_string()];
        let models = HashMap::from([
            ("parent".to_string(), parent),
            (
                "child".to_string(),
                int_key_model("child", "user_email", 0.0),
            ),
        ]);
        let parent_rule = single_rule("parent", vec![]);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "user_email".to_string(),
                references: vec!["parent.email".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                cardinality: CardinalityMode::ExactRows,
                null_label: "null".to_string(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };
        let config = GeneratorConfig {
            rows_per_table: HashMap::from([("parent".to_string(), 30), ("child".to_string(), 60)]),
            seed: Some(17),
            enforce_min_max_values: true,
        };

        let data = generate(&models, &rules, &config).unwrap();
        let parent_emails: Vec<&str> = data.tables["parent"]
            .iter()
            .filter_map(|row| row[1].as_str())
            .collect();
        let distinct: std::collections::HashSet<&str> = parent_emails.iter().copied().collect();
        assert_eq!(distinct.len(), 30, "a referenced PII key must stay unique");
        assert!(parent_emails
            .iter()
            .all(|value| PiiProvider::Email.matches_format(value)));
        assert!(!parent_emails
            .iter()
            .any(|value| value.starts_with("__pii_level_")));

        let parent_set: std::collections::HashSet<&str> = distinct.clone();
        for row in data.tables["child"].iter() {
            let value = row[0].as_str().expect("child key is a string");
            assert!(parent_set.contains(value), "orphan child key {value}");
        }
    }

    // ─── issue #114 A: keep leading-zero code strings ───

    #[test]
    fn should_preserve_code_strings_whose_numeric_form_does_not_round_trip() {
        // A numeric-looking categorical level like "0510" must not be coerced
        // to the number 510: the leading zero is significant. Only values whose
        // canonical numeric form equals the original string are emitted as
        // numbers ("42" -> 42), everything else stays a string.
        let cases: &[(&str, Value)] = &[
            ("0510", Value::String("0510".to_string())),
            ("001", Value::String("001".to_string())),
            ("1.50", Value::String("1.50".to_string())),
            ("007.5", Value::String("007.5".to_string())),
            // "1e5" parses to 100000.0, whose to_string ("100000") differs from
            // the original spelling, so the string must be preserved.
            ("1e5", Value::String("1e5".to_string())),
            ("abc", Value::String("abc".to_string())),
            ("42", Value::from(42_i64)),
            ("-3", Value::from(-3_i64)),
            ("0", Value::from(0_i64)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                numeric_value_or_string((*input).to_string()),
                *expected,
                "numeric_value_or_string({input:?})"
            );
        }
    }

    #[test]
    fn should_generate_leading_zero_categorical_levels_as_strings() {
        // Integration: a Numerical column whose marginal is a categorical
        // dictionary of code strings must emit the strings verbatim.
        let model = ColumnModel {
            logical_type: LogicalType::Numerical,
            marginal: Marginal::Categorical(CategoricalParams {
                values: vec!["0510".to_string(), "0511".to_string()],
                weights: vec![0.5, 0.5],
            }),
            ..Default::default()
        };
        let first = gen_column_value(Some(&model), 0.1, true);
        let second = gen_column_value(Some(&model), 0.9, true);
        assert_eq!(first, Value::String("0510".to_string()));
        assert_eq!(second, Value::String("0511".to_string()));
        assert!(first.is_string() && second.is_string());
    }

    // ─── issue #114 C: actionable upper bound in uniqueness errors ───

    #[test]
    fn categorical_uniqueness_error_suggests_parent_row_cap() {
        let mut columns = HashMap::new();
        columns.insert(
            "k".to_string(),
            ColumnModel {
                logical_type: LogicalType::Numerical,
                rounding: Some(0),
                marginal: Marginal::Categorical(CategoricalParams {
                    values: vec!["1".to_string(), "2".to_string(), "3".to_string()],
                    weights: vec![1.0 / 3.0; 3],
                }),
                ..Default::default()
            },
        );
        let parent = TableModel {
            version: 1,
            table: "parent".to_string(),
            dialect: "mysql".to_string(),
            schema: None,
            provenance: Provenance {
                source: "test".to_string(),
                converter_version: None,
                sdv_version: None,
                truncated: false,
                trained_rows: None,
            },
            pk: vec!["k".to_string()],
            columns,
            copula: CopulaInfo {
                column_order: vec!["k".to_string()],
                correlation: vec![vec![1.0]],
            },
            unique_columns: Vec::new(),
            fk_cardinality: Default::default(),
        };
        let mut models = HashMap::new();
        models.insert("parent".to_string(), parent);
        models.insert("child".to_string(), int_key_model("child", "k", 0.0));

        let mut parent_rule = single_rule("parent", vec![]);
        parent_rule.rows = Some(10);
        let child_rule = single_rule(
            "child",
            vec![Relationship {
                pk: "k".to_string(),
                references: vec!["parent.k".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![parent_rule, child_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("impossible uniqueness must error");
        assert!(
            err.contains("parent.k"),
            "error must name the column: {err}"
        );
        assert!(
            err.contains("at most 3"),
            "error must suggest the categorical-level upper bound: {err}"
        );
    }

    #[test]
    fn fk_pool_uniqueness_error_suggests_parent_row_cap() {
        fn two_level_model(table: &str, column: &str) -> TableModel {
            let mut columns = HashMap::new();
            columns.insert(
                column.to_string(),
                ColumnModel {
                    logical_type: LogicalType::Numerical,
                    rounding: Some(0),
                    marginal: Marginal::Categorical(CategoricalParams {
                        values: vec!["1".to_string(), "2".to_string()],
                        weights: vec![0.5, 0.5],
                    }),
                    ..Default::default()
                },
            );
            TableModel {
                version: 1,
                table: table.to_string(),
                dialect: "mysql".to_string(),
                schema: None,
                provenance: Provenance {
                    source: "test".to_string(),
                    converter_version: None,
                    sdv_version: None,
                    truncated: false,
                    trained_rows: None,
                },
                pk: vec![column.to_string()],
                columns,
                copula: CopulaInfo {
                    column_order: vec![column.to_string()],
                    correlation: vec![vec![1.0]],
                },
                unique_columns: Vec::new(),
                fk_cardinality: Default::default(),
            }
        }

        let mut models = HashMap::new();
        models.insert("a".to_string(), two_level_model("a", "id"));
        models.insert("b".to_string(), two_level_model("b", "a_id"));
        models.insert("c".to_string(), int_key_model("c", "b_a_id", 0.0));

        let mut a_rule = single_rule("a", vec![]);
        a_rule.rows = Some(2);
        let mut b_rule = single_rule(
            "b",
            vec![Relationship {
                pk: "a_id".to_string(),
                references: vec!["a.id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        b_rule.rows = Some(5);
        let c_rule = single_rule(
            "c",
            vec![Relationship {
                pk: "b_a_id".to_string(),
                references: vec!["b.a_id".to_string()],
                pool_strategy: PoolStrategy::Projection { unique: false },
                null_label: "null".to_string(),
                cardinality: Default::default(),
                derive: Vec::new(),
            }],
        );
        let rules = SynthRules {
            version: "1".to_string(),
            tables: vec![a_rule, b_rule, c_rule],
        };

        let err = generate(&models, &rules, &GeneratorConfig::default())
            .expect_err("pool smaller than row count must error");
        assert!(err.contains("b.a_id"), "error must name the column: {err}");
        assert!(
            err.contains("at most 2"),
            "error must suggest the FK pool upper bound: {err}"
        );
    }
}

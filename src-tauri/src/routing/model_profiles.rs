//! Model capability profiling.
//!
//! Builds model scorecards from historical `phase_token_usage` and `learning_outcomes`
//! data, enabling cost-per-quality optimization and model comparison.

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::database::pg::PgDb;

// =============================================================================
// Types
// =============================================================================

/// Performance profile for a specific AI model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    pub model_id: String,
    /// Overall pass rate across all runs using this model.
    pub pass_rate: f64,
    /// Average iterations per run.
    pub mean_iterations: f64,
    /// Average duration per run (ms).
    pub mean_duration_ms: f64,
    /// Average cost per run (USD), over the runs of known cost. `None` when no
    /// run has one.
    pub avg_cost_per_run_usd: Option<f64>,
    /// Cost per successful run (total_cost / successful_runs). `None` when the
    /// cost is unknown or nothing succeeded.
    pub cost_per_success_usd: Option<f64>,
    /// Cost efficiency score: pass_rate / avg_cost (higher = better bang for
    /// buck). `None` when the cost is unknown.
    pub cost_efficiency_score: Option<f64>,
    /// Number of runs analyzed.
    pub trial_count: u32,
    /// When this profile was last computed.
    pub last_updated: String,
    /// Average prompt cache hit rate (0.0-1.0) for this model.
    pub avg_cache_hit_rate: f64,
    /// Average USD saved per run through prompt caching.
    pub avg_cache_savings_usd: f64,
    /// Performance breakdown by task type (empty until task categorization data exists).
    pub performance_by_task_type: Vec<TaskTypePerformance>,
}

/// Performance metrics for a specific task type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskTypePerformance {
    pub task_type: String,
    pub pass_rate: f64,
    pub trial_count: u32,
}

/// Recommendation for which model to use, optionally constrained by budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRecommendation {
    pub model_id: String,
    pub reason: String,
    pub pass_rate: f64,
    /// `None` when the model's cost is unknown.
    pub cost_efficiency_score: Option<f64>,
    /// `None` when the model's cost is unknown.
    pub avg_cost_per_run_usd: Option<f64>,
}

// =============================================================================
// Profile computation
// =============================================================================

/// Build a model profile from historical data.
///
/// Joins `phase_token_usage` (for model and cost) with `learning_outcomes`
/// (for success/failure) over the specified number of days.
pub async fn build_model_profile(
    pg: &PgDb,
    model_id: &str,
    days: i64,
) -> Result<Option<ModelProfile>, String> {
    let period_start = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();

    let data = pg.build_model_profile_data(model_id, &period_start).await?;

    let (run_count, success_count, avg_iterations, avg_duration_ms, avg_cost) = match data {
        Some(d) => d,
        None => return Ok(None),
    };

    if run_count == 0 {
        return Ok(None);
    }

    let pass_rate = success_count as f64 / run_count as f64;
    let cost_per_success = avg_cost
        .filter(|_| success_count > 0)
        .map(|cost| (cost * run_count as f64) / success_count as f64);
    // Populate cache metrics from phase_token_usage cache columns.
    let (avg_cache_hit_rate, avg_cache_savings_usd) = pg
        .get_model_cache_stats(model_id, &period_start)
        .await
        .unwrap_or((0.0, 0.0));

    let cost_efficiency = avg_cost.map(|cost| cost_efficiency(pass_rate, cost, avg_cache_hit_rate));

    Ok(Some(ModelProfile {
        model_id: model_id.to_string(),
        pass_rate,
        mean_iterations: avg_iterations,
        mean_duration_ms: avg_duration_ms,
        avg_cost_per_run_usd: avg_cost,
        cost_per_success_usd: cost_per_success,
        cost_efficiency_score: cost_efficiency,
        trial_count: run_count as u32,
        last_updated: chrono::Utc::now().to_rfc3339(),
        avg_cache_hit_rate,
        avg_cache_savings_usd,
        performance_by_task_type: Vec::new(),
    }))
}

/// Pass rate per dollar, or 0 for a model that is free.
///
/// Factors in cache reuse: models that achieve high cache hit rates get a boost
/// because effective cost is lower than nominal cost.
fn cost_efficiency(pass_rate: f64, avg_cost: f64, avg_cache_hit_rate: f64) -> f64 {
    if avg_cost <= 0.0 {
        return 0.0;
    }
    let effective_cost = avg_cost * (1.0 - avg_cache_hit_rate * 0.5);
    if effective_cost > 0.0 {
        pass_rate / effective_cost
    } else {
        pass_rate / avg_cost
    }
}

/// Most cost-efficient first. `None` orders below every score, so a model of
/// unknown cost comes last.
fn by_efficiency(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
}

/// Build profiles for all models seen in the last N days.
pub async fn build_all_profiles(pg: &PgDb, days: i64) -> Result<Vec<ModelProfile>, String> {
    let period_start = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();

    let models = pg.get_distinct_models(&period_start).await?;

    let mut profiles = Vec::new();
    for model_id in &models {
        if let Some(profile) = build_model_profile(pg, model_id, days).await? {
            profiles.push(profile);
        }
    }

    // Sort by cost efficiency (best first)
    profiles.sort_by(|a, b| by_efficiency(a.cost_efficiency_score, b.cost_efficiency_score));

    Ok(profiles)
}

/// Get model recommendations, optionally constrained by budget.
pub async fn get_model_recommendation(
    pg: &PgDb,
    budget_constraint_usd: Option<f64>,
) -> Result<Vec<ModelRecommendation>, String> {
    let profiles = build_all_profiles(pg, 30).await?;
    Ok(recommend(profiles, budget_constraint_usd))
}

/// A model of unknown cost is not known to fit a budget, so it is left out when
/// one is given; without a budget it stays and sorts last.
fn recommend(
    profiles: Vec<ModelProfile>,
    budget_constraint_usd: Option<f64>,
) -> Vec<ModelRecommendation> {
    let mut recommendations: Vec<ModelRecommendation> = profiles
        .into_iter()
        .filter(|p| p.trial_count >= 3) // Need at least 3 runs for a recommendation
        .filter(|p| match budget_constraint_usd {
            Some(budget) => p.avg_cost_per_run_usd.is_some_and(|cost| cost <= budget),
            None => true,
        })
        .map(|p| {
            let reason = match (p.avg_cost_per_run_usd, p.cost_efficiency_score) {
                (Some(cost), Some(efficiency)) => format!(
                    "{:.0}% pass rate at ${:.4}/run ({} runs). Cost efficiency: {:.1}",
                    p.pass_rate * 100.0,
                    cost,
                    p.trial_count,
                    efficiency
                ),
                _ => format!(
                    "{:.0}% pass rate ({} runs), cost unknown",
                    p.pass_rate * 100.0,
                    p.trial_count
                ),
            };

            ModelRecommendation {
                model_id: p.model_id,
                reason,
                pass_rate: p.pass_rate,
                cost_efficiency_score: p.cost_efficiency_score,
                avg_cost_per_run_usd: p.avg_cost_per_run_usd,
            }
        })
        .collect();

    recommendations.sort_by(|a, b| by_efficiency(a.cost_efficiency_score, b.cost_efficiency_score));
    recommendations
}

// =============================================================================
// Database persistence
// =============================================================================

/// Save a model profile to the database.
pub async fn save_model_profile(pg: &PgDb, profile: &ModelProfile) -> Result<(), String> {
    let id = format!("mp-{}", uuid::Uuid::new_v4());
    let profile_json = serde_json::to_string(profile)
        .map_err(|e| format!("Failed to serialize profile: {}", e))?;
    let trial_count = i32::try_from(profile.trial_count).unwrap_or(i32::MAX);

    pg.save_model_profile(
        &id,
        &profile.model_id,
        &profile_json,
        trial_count,
        &profile.last_updated,
    )
    .await
}

/// Load all saved model profiles.
pub async fn list_model_profiles(pg: &PgDb) -> Result<Vec<ModelProfile>, String> {
    let jsons = pg.list_model_profiles().await?;
    Ok(jsons
        .into_iter()
        .filter_map(|json| serde_json::from_str(&json).ok())
        .collect())
}

/// Refresh all model profiles (rebuild from historical data and persist).
pub async fn refresh_all_profiles(pg: &PgDb, days: i64) -> Result<Vec<ModelProfile>, String> {
    let profiles = build_all_profiles(pg, days).await?;

    for profile in &profiles {
        save_model_profile(pg, profile).await?;
    }

    info!("Refreshed {} model profiles", profiles.len());
    Ok(profiles)
}

#[cfg(test)]
mod tests {
    use super::{
        cost_efficiency, list_model_profiles, recommend, save_model_profile, ModelProfile,
    };

    fn profile(model_id: &str, avg_cost: Option<f64>) -> ModelProfile {
        ModelProfile {
            model_id: model_id.to_string(),
            pass_rate: 0.5,
            mean_iterations: 1.0,
            mean_duration_ms: 1.0,
            avg_cost_per_run_usd: avg_cost,
            cost_per_success_usd: avg_cost.map(|c| c * 2.0),
            cost_efficiency_score: avg_cost.map(|c| cost_efficiency(0.5, c, 0.0)),
            trial_count: 3,
            last_updated: String::new(),
            avg_cache_hit_rate: 0.0,
            avg_cache_savings_usd: 0.0,
            performance_by_task_type: Vec::new(),
        }
    }

    /// The column is a 4-byte integer; binding an i64 to it failed every save.
    #[tokio::test]
    async fn a_saved_profile_is_listed_with_its_latest_figures() {
        let pg = crate::database::pg::PgDb::new_for_test().await;
        save_model_profile(&pg, &profile("m", None))
            .await
            .expect("first save");
        save_model_profile(&pg, &profile("m", Some(0.0042)))
            .await
            .expect("second save");

        let saved = list_model_profiles(&pg).await.expect("list");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].avg_cost_per_run_usd, Some(0.0042));
    }

    fn ids(budget: Option<f64>) -> Vec<String> {
        recommend(
            vec![
                profile("unknown", None),
                profile("dear", Some(2.0)),
                profile("cheap", Some(0.0042)),
            ],
            budget,
        )
        .into_iter()
        .map(|r| r.model_id)
        .collect()
    }

    /// An unknown cost used to read as 0, which passes every budget.
    #[test]
    fn model_profiles_of_unknown_cost_fit_no_budget_and_sort_last() {
        assert_eq!(ids(None), ["cheap", "dear", "unknown"]);
        assert_eq!(ids(Some(1.0)), ["cheap"]);
    }

    #[test]
    fn model_profiles_say_when_the_cost_is_unknown() {
        let reasons: Vec<String> = recommend(
            vec![profile("unknown", None), profile("cheap", Some(0.0042))],
            None,
        )
        .into_iter()
        .map(|r| r.reason)
        .collect();
        assert!(reasons[0].contains("$0.0042/run"), "{}", reasons[0]);
        assert!(reasons[1].contains("cost unknown"), "{}", reasons[1]);
    }
}

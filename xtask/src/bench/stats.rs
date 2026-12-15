//! Statistiques de bench : médiane, percentiles (nearest-rank), IQR, Tukey.
//!
//! La médiane est la statistique primaire du gate (robuste aux outiers) ;
//! les outiers sont signalés (bornes de Tukey), jamais supprimés —
//! supprimer des échantillons masquerait une régression réelle.

/// Percentile nearest-rank sur un échantillon **trié** :
/// `p50 de [1..=9] = 5`, `p95 de [1..=100] = 95`.
#[must_use]
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.clamp(1, sorted.len()) - 1;
    Some(sorted[idx])
}

/// Médiane sur un échantillon **trié**.
#[must_use]
pub fn median(sorted: &[f64]) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

/// Écart interquartile (Q3 − Q1) sur un échantillon **trié**.
#[must_use]
pub fn iqr(sorted: &[f64]) -> Option<f64> {
    let q1 = percentile(sorted, 25.0)?;
    let q3 = percentile(sorted, 75.0)?;
    Some(q3 - q1)
}

/// Outliers de Tukey sur un échantillon **trié** : valeurs strictement hors
/// de `[Q1 − 1.5·IQR, Q3 + 1.5·IQR]`. Signalés dans le rapport, conservés
/// dans les statistiques.
#[must_use]
pub fn tukey_outliers(sorted: &[f64]) -> Vec<f64> {
    let Some(q1) = percentile(sorted, 25.0) else {
        return Vec::new();
    };
    let q3 = percentile(sorted, 75.0).unwrap_or(q1);
    let spread = q3 - q1;
    let lo = q1 - 1.5 * spread;
    let hi = q3 + 1.5 * spread;
    sorted
        .iter()
        .copied()
        .filter(|v| *v < lo || *v > hi)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_nearest_rank() {
        let v: Vec<f64> = (1..=9).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), Some(5.0));
        assert_eq!(percentile(&v, 100.0), Some(9.0));
        assert_eq!(percentile(&v, 1.0), Some(1.0));
        let w: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&w, 95.0), Some(95.0));
        assert_eq!(percentile(&w, 99.0), Some(99.0));
    }

    #[test]
    fn median_even_odd_empty() {
        assert_eq!(median(&[1.0, 2.0, 3.0]), Some(2.0));
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[7.0]), Some(7.0));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn iqr_and_tukey() {
        let v: Vec<f64> = (1..=10).map(f64::from).collect();
        // Q1 = nearest-rank p25 de 10 éléments = 3 ; Q3 = p75 = 8 ; IQR = 5.
        assert_eq!(iqr(&v), Some(5.0));
        assert!(
            tukey_outliers(&v).is_empty(),
            "1..=10 n'a pas d'outier Tukey"
        );
        let with_outlier: Vec<f64> = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 100.0]
            .into_iter()
            .collect();
        let o = tukey_outliers(&with_outlier);
        assert_eq!(o, vec![100.0], "un seul outier attendu");
    }
}

//! Decides whether two sets of measurements differ by more than their own scatter.

/// Above this many values the exact distribution is replaced by the normal approximation.
const MAX_EXACT: usize = 100;

/// Differences with a p-value below this count as significant.
pub const ALPHA: f64 = 0.05;

/// Two-sided p-value of the Mann-Whitney U test. It compares ranks, so it does not assume a normal
/// distribution and a single outlier has little weight.
///
/// Returns `None` if there are too few values for any result to be significant.
pub fn p_value(a: &[f64], b: &[f64]) -> Option<f64> {
    let (n, total) = (a.len(), a.len() + b.len());
    if n == 0 || b.is_empty() || 2.0 / combinations(total, n) >= ALPHA {
        return None;
    }

    let mut values: Vec<(f64, bool)> = a.iter().map(|&v| (v, true)).collect();
    values.extend(b.iter().map(|&v| (v, false)));
    values.sort_by(|x, y| x.0.total_cmp(&y.0));

    // Equal values share the mean of their ranks. All ranks are doubled to keep them whole.
    let mut ranks = Vec::with_capacity(total);
    let mut ties = 0.0;
    for group in values.chunk_by(|x, y| x.0 == y.0) {
        let (first, size) = (ranks.len() + 1, group.len());
        ranks.extend(std::iter::repeat_n(2 * first + size - 1, size));
        ties += (size.pow(3) - size) as f64;
    }
    let observed: usize = (0..total).filter(|&i| values[i].1).map(|i| ranks[i]).sum();
    let expected = n * (total + 1);
    let deviation = observed.abs_diff(expected);

    if total <= MAX_EXACT {
        let ways = rank_sums(&ranks, n);
        let extreme: f64 = (0..ways.len())
            .filter(|s| s.abs_diff(expected) >= deviation)
            .map(|s| ways[s])
            .sum();
        return Some((extreme / combinations(total, n)).min(1.0));
    }
    let (n, m, t) = (n as f64, b.len() as f64, total as f64);
    let variance = n * m / 12.0 * (t + 1.0 - ties / (t * (t - 1.0)));
    if variance <= 0.0 {
        return Some(1.0);
    }
    let z = (deviation as f64 / 2.0 - 0.5).max(0.0) / variance.sqrt();
    Some(erfc(z / std::f64::consts::SQRT_2))
}

/// 95% confidence interval of the change from `a` to `b` in percent (Hodges-Lehmann, from the
/// ratios of all pairs). `None` if there are too few values or a value of `a` is not positive.
pub fn change_interval_pct(a: &[f64], b: &[f64]) -> Option<[f64; 2]> {
    p_value(a, b)?;
    if a.iter().any(|&v| v <= 0.0) {
        return None;
    }
    let mut ratios: Vec<f64> = a
        .iter()
        .flat_map(|x| b.iter().map(move |y| y / x))
        .collect();
    ratios.sort_by(f64::total_cmp);

    let (n, m, total) = (a.len(), b.len(), a.len() + b.len());
    let skip = if total <= MAX_EXACT {
        let ranks: Vec<usize> = (1..=total).collect();
        let ways = rank_sums(&ranks, n);
        let limit = ALPHA / 2.0 * combinations(total, n);
        let mut cumulative = 0.0;
        ways.iter()
            .skip(n * (n + 1) / 2)
            .take_while(|&&w| {
                cumulative += w;
                cumulative <= limit
            })
            .count()
    } else {
        let (n, m, t) = (n as f64, m as f64, total as f64);
        (n * m / 2.0 - 1.96 * (n * m * (t + 1.0) / 12.0).sqrt()) as usize
    };
    let first = skip.checked_sub(1)?;
    let pct = |ratio: f64| (ratio - 1.0) * 100.0;
    Some([pct(ratios[first]), pct(ratios[ratios.len() - 1 - first])])
}

/// Positions of values that are far from the median: a modified z-score above 3.5 (Iglewicz and
/// Hoaglin) and at least 5% away, so that very steady runs are not flagged for tiny differences.
pub fn outliers(values: &[f64]) -> Vec<usize> {
    let median_of = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        crate::normalizer::median(&v)
    };
    let median = median_of(values.to_vec());
    let mad = median_of(values.iter().map(|v| (v - median).abs()).collect());
    (0..values.len())
        .filter(|&i| {
            let distance = (values[i] - median).abs();
            0.6745 * distance > 3.5 * mad && distance > 0.05 * median.abs()
        })
        .collect()
}

/// For every sum, the number of ways to pick `n` of the ranks that add up to it.
fn rank_sums(ranks: &[usize], n: usize) -> Vec<f64> {
    let max: usize = ranks.iter().sum();
    let mut ways = vec![vec![0.0; max + 1]; n + 1];
    ways[0][0] = 1.0;
    for &r in ranks {
        for k in (1..=n).rev() {
            let (fewer, exactly) = ways.split_at_mut(k);
            for s in r..=max {
                exactly[0][s] += fewer[k - 1][s - r];
            }
        }
    }
    ways.swap_remove(n)
}

fn combinations(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |c, i| c * (n - i) as f64 / (i + 1) as f64)
}

/// Complementary error function for x >= 0 (Abramowitz and Stegun 7.1.26, error below 2e-7).
fn erfc(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let poly =
        0.254829592 + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429)));
    t * poly * (-x * x).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: f64, expected: f64) {
        assert!((got - expected).abs() < 1e-6, "{got} != {expected}");
    }

    #[test]
    fn test_p_value_matches_enumeration() {
        // Fully separated: 2 of the C(8, 4) = 70 orderings are this extreme.
        let (a, b) = ([1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]);
        close(p_value(&a, &b).unwrap(), 2.0 / 70.0);
        close(p_value(&b, &a).unwrap(), 2.0 / 70.0);
        close(p_value(&a, &a).unwrap(), 1.0);
        close(p_value(&[5.0; 7], &[5.0; 7]).unwrap(), 1.0);
    }

    #[test]
    fn test_p_value_with_ties() {
        // Expected values from enumerating all orderings in Python.
        let cases: [(&[f64], &[f64], f64); 4] = [
            (
                &[13.0, 14.0, 11.0, 16.0],
                &[20.0, 15.0, 14.0, 14.0],
                0.314285714,
            ),
            (
                &[10.0, 16.0, 18.0, 14.0, 10.0],
                &[16.0, 21.0, 21.0, 18.0, 17.0, 15.0, 14.0],
                0.108585859,
            ),
            (
                &[14.0, 13.0, 10.0, 20.0, 14.0, 14.0, 13.0],
                &[15.0, 17.0, 17.0, 23.0, 18.0, 14.0, 22.0],
                0.020396270,
            ),
            (
                &[15.0, 20.0, 16.0, 18.0, 13.0, 12.0],
                &[16.0, 20.0, 17.0, 14.0],
                0.576190476,
            ),
        ];
        for (a, b, expected) in cases {
            close(p_value(a, b).unwrap(), expected);
        }
    }

    #[test]
    fn test_too_few_values_give_no_verdict() {
        assert!(p_value(&[1.0, 2.0, 3.0], &[7.0, 8.0, 9.0]).is_none());
        assert!(change_interval_pct(&[1.0; 3], &[2.0; 3]).is_none());
        assert!(p_value(&[], &[1.0]).is_none());
    }

    #[test]
    fn test_normal_approximation_continues_the_exact_test() {
        let sample = |n: usize, shift: f64| -> Vec<f64> {
            (0..n).map(|i| (i * 37 % 101) as f64 + shift).collect()
        };
        let exact = p_value(&sample(50, 0.0), &sample(50, 12.5)).unwrap();
        let approximate = p_value(&sample(50, 0.0), &sample(51, 12.5)).unwrap();
        assert!((exact - approximate).abs() < 0.02, "{exact} {approximate}");
    }

    #[test]
    fn test_interval_excludes_zero_only_if_significant() {
        let a = [10.0, 10.1, 9.9, 10.2, 9.8, 10.05, 9.95];
        for shift in [0.0, 0.05, 0.1, 0.2, 0.3, 0.5, 2.0] {
            let b: Vec<f64> = a.iter().map(|v| v + shift + 0.001).collect();
            let [low, high] = change_interval_pct(&a, &b).unwrap();
            let p = p_value(&a, &b).unwrap();
            assert_eq!(low > 0.0, p < ALPHA, "shift {shift}: {low}..{high}, p {p}");
            assert!(low <= high);
        }
    }

    #[test]
    fn test_outliers() {
        assert_eq!(outliers(&[5.0, 5.1, 4.9, 9.0, 5.0]), [3]);
        assert!(outliers(&[5.0, 5.0, 5.0, 5.0, 5.01]).is_empty());
        assert!(outliers(&[5.0, 6.0, 4.0, 5.5, 4.5]).is_empty());
    }
}

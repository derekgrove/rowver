//! Built-in recipe functions: per-event list reductions, masking, indexing, sorting, and
//! physics kinematics (delegating vectorized kernels to `hep-columns`). See the README's
//! "Functions, exactly" section for bit-exact rules.

use crate::array::{adopt, lacking, not_truth, together, unlike, Array, Constant, Store, Values};
use crate::kind::Kind;
use crate::{data, problem, Result};
use hep_columns::vectors::Momentum;
use std::borrow::Cow;
use std::sync::Arc;

/// Split a list-per-event array into its offsets and values, or refuse by name.
fn lists<'a>(array: &'a Array, what: &str) -> Result<(&'a Arc<Vec<usize>>, &'a Values)> {
    match array {
        Array::Object { offsets, values } => Ok((offsets, values)),
        Array::Constant(_) => Err(problem(format!("{what} requires a per-event list, not a scalar value (for constant predicates in `and`/`or`, short-circuit evaluation only skips the right-hand side if the constant determines the result)"))),
        _ => Err(problem(format!("{what} needs a list per event"))),
    }
}

/// Apply a float function to every value, in the float kind of the input.
pub(crate) fn float_map(array: &Array, function: fn(f64) -> f64) -> Result<Array> {
    array.map_values(
        |constant| {
            Ok(Array::Constant(Constant::Float(function(
                constant.alone(1)?.number(0),
            ))))
        },
        |values| {
            let kind = values.kind.floating();
            Ok(Values::float(
                kind,
                values
                    .as_floats()
                    .iter()
                    .map(|&value| kind.round(function(value)))
                    .collect(),
            ))
        },
    )
}

/// Apply a function that keeps the kind to every value; `what` names it in a refusal.
pub(crate) fn same_map(
    array: &Array,
    what: &str,
    whole: fn(i64) -> i64,
    float: fn(f64) -> f64,
) -> Result<Array> {
    let fixed = |constant: &Constant| match constant {
        Constant::Whole(value) => Ok(Array::Constant(Constant::Whole(whole(*value)))),
        Constant::Float(value) => Ok(Array::Constant(Constant::Float(float(*value)))),
        Constant::Missing(key) => Err(lacking(key, &format!("a number in {what}"))),
        Constant::Truth(_) => Ok(array.clone()),
        Constant::Text(text) => Err(problem(format!(
            "{what} needs a number, not the text {text:?}"
        ))),
    };
    array.map_values(fixed, |values| {
        Ok(match &values.store {
            Store::Whole(held) => Values::whole(
                values.kind,
                held.iter().map(|v| values.kind.wrap(whole(*v))).collect(),
            ),
            Store::Float(held) => {
                Values::float(values.kind, held.iter().map(|v| float(*v)).collect())
            }
        })
    })
}

/// Round each value to the nearest integer (ties to even), preserving the column's [`Kind`].
/// Rejects `b1` booleans (matching our difference from NumPy, which promotes booleans to float16).
pub(crate) fn rounded(array: &Array) -> Result<Array> {
    let truth = match array {
        Array::Constant(constant) => matches!(constant, Constant::Truth(_)),
        _ => array.shape().is_some_and(|(kind, _)| kind == Kind::B1),
    };
    if truth {
        return Err(problem("round rounds numbers, not true-or-false values: leave round out for a true-or-false one, or round a number"));
    }
    same_map(array, "round", |v| v, libm::rint)
}

/// Say for every value whether it is a finite number.
pub(crate) fn finite(array: &Array) -> Result<Array> {
    array.map_values(
        |constant| {
            Ok(Array::Constant(Constant::Truth(
                constant.alone(1)?.number(0).is_finite(),
            )))
        },
        |values| {
            Ok(Values::whole(
                Kind::B1,
                values
                    .as_floats()
                    .iter()
                    .map(|v| v.is_finite() as i64)
                    .collect(),
            ))
        },
    )
}

/// The lesser or greater of two arrays value by value, in their common kind, as NumPy's `minimum`
/// and `maximum`: a NaN on either side (the first when both), else the left one only when it is
/// strictly less (greater), so that between equal values the right one is given.
pub(crate) fn pairwise(left: &Array, right: &Array, greatest: bool) -> Result<Array> {
    let float = move |x: f64, y: f64| {
        // No comparison with a NaN is true, so that a NaN on the right is given too.
        let beats = if greatest { x > y } else { x < y };
        if x.is_nan() || beats {
            x
        } else {
            y
        }
    };
    let whole = move |kind: Kind, x: i64, y: i64| {
        let (a, b) = (kind.widen(x), kind.widen(y));
        let beats = if greatest { a > b } else { a < b };
        if beats {
            x
        } else {
            y
        }
    };
    let apply = |a: &Values, b: &Values| -> Result<Values> {
        let (a, b) = together(a, b)?;
        Ok(match (&a.store, &b.store) {
            (Store::Float(x), Store::Float(y)) => Values::float(
                a.kind,
                x.iter().zip(y.iter()).map(|(x, y)| float(*x, *y)).collect(),
            ),
            (Store::Whole(x), Store::Whole(y)) => Values::whole(
                a.kind,
                x.iter()
                    .zip(y.iter())
                    .map(|(x, y)| whole(a.kind, *x, *y))
                    .collect(),
            ),
            _ => unreachable!("one kind"),
        })
    };
    left.zip(
        right,
        &adopt,
        &|a, b| Ok(apply(&a.alone(1)?, &b.alone(1)?)?.constant()),
        &apply,
    )
}

/// A float function of two arrays (hypot, atan2), value by value, in their common float kind.
pub(crate) fn float_pair(
    left: &Array,
    right: &Array,
    function: fn(f64, f64) -> f64,
) -> Result<Array> {
    let apply = |a: &Values, b: &Values| -> Result<Values> {
        let (a, b) = together(a, b)?;
        let kind = a.kind.floating();
        let (ax, bx) = (a.as_floats(), b.as_floats());
        let values = ax
            .iter()
            .zip(bx.iter())
            .map(|(&x, &y)| kind.round(function(x, y)));
        Ok(Values::float(kind, values.collect()))
    };
    left.zip(
        right,
        &adopt,
        &|a, b| {
            Ok(Constant::Float(function(
                a.alone(1)?.number(0),
                b.alone(1)?.number(0),
            )))
        },
        &apply,
    )
}

/// Return true if `array` is a column of an unsigned kind (including `b1`).
fn unsigned(array: &Array) -> bool {
    array.shape().is_some_and(|(kind, _)| kind.unsigned())
}

/// Elementwise absolute value (no-op for unsigned kinds including `b1`).
pub(crate) fn magnitude(array: &Array) -> Result<Array> {
    if unsigned(array) {
        return Ok(array.clone());
    }
    same_map(array, "abs", i64::wrapping_abs, f64::abs)
}

/// Elementwise sign (`-1`, `0`, or `1` in the input's kind; `+0.0` for `±0.0` and `NaN` for `NaN`, matching NumPy).
pub(crate) fn sign(array: &Array) -> Result<Array> {
    let float = |value: f64| match value {
        _ if value.is_nan() => value,
        _ if value == 0.0 => 0.0,
        _ => value.signum(),
    };
    if unsigned(array) {
        return same_map(array, "sign", |value| (value != 0) as i64, float);
    }
    same_map(array, "sign", i64::signum, float)
}

/// Elementwise unary negation (wrapping for integer kinds; rejects `b1` booleans).
pub(crate) fn negated(array: &Array) -> Result<Array> {
    let truth =
        || problem("- needs a number, not a true-or-false value: write if(x, -1, 0), or not x");
    let fixed = |constant: &Constant| match constant {
        Constant::Whole(value) => Ok(Array::Constant(Constant::Whole(value.wrapping_neg()))),
        Constant::Float(value) => Ok(Array::Constant(Constant::Float(-value))),
        Constant::Truth(_) => Err(truth()),
        Constant::Missing(key) => Err(lacking(key, "a number")),
        Constant::Text(text) => Err(problem(format!("- needs a number, not the text {text:?}"))),
    };
    array.map_values(fixed, |values| match &values.store {
        Store::Float(held) => Ok(Values::float(
            values.kind,
            held.iter().map(|v| -v).collect(),
        )),
        Store::Whole(_) if values.kind == Kind::B1 => Err(truth()),
        Store::Whole(held) => Ok(Values::whole(
            values.kind,
            held.iter()
                .map(|v| values.kind.wrap(v.wrapping_neg()))
                .collect(),
        )),
    })
}

/// Each truth value turned over, for `not`: it takes only true-or-false values.
pub(crate) fn denied(array: &Array) -> Result<Array> {
    let fixed = |constant: &Constant| match constant {
        Constant::Truth(truth) => Ok(Array::Constant(Constant::Truth(!truth))),
        Constant::Missing(key) => Err(lacking(key, "a true-or-false value")),
        Constant::Text(text) => Err(problem(format!(
            "not needs a true-or-false value, not the text {text:?}"
        ))),
        _ => Err(not_truth("not", "a number")),
    };
    array.map_values(fixed, |values| {
        Ok(Values::whole(
            Kind::B1,
            values.truths("not")?.iter().map(|v| 1 - v).collect(),
        ))
    })
}

/// How many members each event's list has, or for true-or-false members how many are true.
pub(crate) fn count(array: &Array) -> Result<Array> {
    let (offsets, values) = lists(array, "count")?;
    let counts = offsets
        .windows(2)
        .map(|pair| match (&values.store, values.kind) {
            (Store::Whole(held), Kind::B1) => held[pair[0]..pair[1]].iter().sum(),
            _ => (pair[1] - pair[0]) as i64,
        });
    Ok(Array::Event(Values::whole(Kind::I8, counts.collect())))
}

/// The sum of each event's list: floats in their kind, whole numbers in 64 bits.
pub(crate) fn sum(array: &Array) -> Result<Array> {
    let (offsets, values) = lists(array, "sum")?;
    let spans = offsets.windows(2);
    Ok(Array::Event(match &values.store {
        Store::Float(held) => {
            let add = |total: f64, value: &f64| values.kind.round(total + value);
            Values::float(
                values.kind,
                spans
                    .map(|pair| held[pair[0]..pair[1]].iter().fold(0.0, add))
                    .collect(),
            )
        }
        Store::Whole(held) => {
            let kind = if values.kind.unsigned() && values.kind != Kind::B1 {
                Kind::U8
            } else {
                Kind::I8
            };
            let add = |total: i64, value: &i64| total.wrapping_add(*value);
            Values::whole(
                kind,
                spans
                    .map(|pair| held[pair[0]..pair[1]].iter().fold(0, add))
                    .collect(),
            )
        }
    }))
}

/// Return whether any (or all, when `every` is true) element in each event's boolean list is true.
pub(crate) fn any_all(array: &Array, every: bool) -> Result<Array> {
    let what = if every { "all" } else { "any" };
    let (offsets, values) = lists(array, what)?;
    let truths = values.truths(what)?;
    let test = |pair: &[usize]| {
        let mut span = truths[pair[0]..pair[1]].iter();
        let holds = if every {
            span.all(|v| *v != 0)
        } else {
            span.any(|v| *v != 0)
        };
        holds as i64
    };
    Ok(Array::Event(Values::whole(
        Kind::B1,
        offsets.windows(2).map(test).collect(),
    )))
}

/// Dispatch a `hep-columns` list kernel using the column's native scalar type (`f64`, `u64`, or `i64`) without rounding.
macro_rules! in_own_numbers {
    ($values:expr, |$held:ident| $kernel:expr) => {
        match &$values.store {
            Store::Float($held) => $kernel,
            Store::Whole(bits) if $values.kind == Kind::U8 => {
                let unsigned: Vec<u64> = bits.iter().map(|value| *value as u64).collect();
                let $held = &unsigned;
                $kernel
            }
            Store::Whole($held) => $kernel,
        }
    };
}

/// Convert scalar fallback `otherwise` into a 1-element [`Values`] promoted to its common kind with `kind`.
fn fallback(otherwise: &Array, kind: Kind, what: &str) -> Result<Values> {
    let Array::Constant(otherwise) = otherwise else {
        return Err(problem(format!(
            "{what} needs a fixed value to use when there is none"
        )));
    };
    otherwise.repeat(otherwise.beside(kind)?.with(kind), 1)
}

/// Values at chosen positions, or `otherwise` where there is no choice, in the kind the two
/// share.
fn filled(
    values: &Values,
    picks: &[Option<usize>],
    otherwise: &Array,
    what: &str,
) -> Result<Values> {
    let fallback = fallback(otherwise, values.kind, what)?;
    let kind = fallback.kind;
    let wide = values.convert(kind)?;
    Ok(match (&wide.store, &fallback.store) {
        (Store::Float(held), Store::Float(other)) => Values::float(
            kind,
            picks
                .iter()
                .map(|pick| pick.map_or(other[0], |at| held[at]))
                .collect(),
        ),
        (Store::Whole(held), Store::Whole(other)) => Values::whole(
            kind,
            picks
                .iter()
                .map(|pick| pick.map_or(other[0], |at| held[at]))
                .collect(),
        ),
        _ => unreachable!("one kind"),
    })
}

/// Positions counting from 0 as a whole-number column, with `otherwise` where there is none.
fn positions_or(picks: &[Option<usize>], otherwise: &Array, what: &str) -> Result<Values> {
    let fallback = match otherwise {
        Array::Constant(Constant::Whole(fallback)) => fallback,
        Array::Constant(Constant::Missing(key)) => return Err(lacking(key, &format!("the whole number {what} uses when there is no member"))),
        _ => return Err(problem(format!("{what} needs a fixed whole number, the same for every event, to use when there is no member"))),
    };
    let positions = picks
        .iter()
        .map(|pick| pick.map_or(*fallback, |at| at as i64));
    Ok(Values::whole(Kind::I8, positions.collect()))
}

/// Computed floats rounded once to `kind`, with `otherwise` where there is none.
fn floats_or(found: &[Option<f64>], kind: Kind, otherwise: &Array, what: &str) -> Result<Values> {
    let fallback = fallback(otherwise, kind, what)?;
    let (kind, fallback) = (fallback.kind, fallback.number(0));
    let values = found
        .iter()
        .map(|value| value.map_or(fallback, |v| kind.round(v)));
    Ok(Values::float(kind, values.collect()))
}

/// The float kind a kernel's result takes: the kind the inputs combine in, as a float.
fn float_kind(arrays: &[&Values]) -> Kind {
    arrays
        .iter()
        .map(|values| values.kind)
        .reduce(Kind::with)
        .map_or(Kind::F8, Kind::floating)
}

/// The least or greatest member of each event's list, or `otherwise` where it is empty: the first
/// one strictly less (greater) than every member before it, as `least_index` finds it.
pub(crate) fn extreme(array: &Array, otherwise: &Array, greatest: bool) -> Result<Array> {
    let what = if greatest { "greatest" } else { "least" };
    let (offsets, values) = lists(array, what)?;
    let places = in_own_numbers!(values, |held| if greatest {
        hep_columns::reduce::argmax(offsets, held)
    } else {
        hep_columns::reduce::argmin(offsets, held)
    });
    let picks: Vec<Option<usize>> = places
        .iter()
        .zip(offsets.iter())
        .map(|(at, start)| at.map(|at| start + at))
        .collect();
    Ok(Array::Event(filled(values, &picks, otherwise, what)?))
}

/// The member at a position of each event's list, counting from 0, or `otherwise`; `what` names it.
pub(crate) fn nth(array: &Array, position: usize, otherwise: &Array, what: &str) -> Result<Array> {
    let (offsets, values) = lists(array, what)?;
    let picks: Vec<Option<usize>> = offsets
        .windows(2)
        .map(|pair| (pair[0] + position < pair[1]).then_some(pair[0] + position))
        .collect();
    Ok(Array::Event(filled(values, &picks, otherwise, what)?))
}

/// Keep the members of each event's list that a true-or-false list of the same shape marks.
pub(crate) fn pick(array: &Array, mask: &Array) -> Result<Array> {
    let (offsets, values) = lists(array, "A pick")?;
    let (others, marks) = lists(mask, "A pick's mask")?;
    let marks = marks.truths("A mask")?;
    if offsets != others {
        return Err(unlike(
            others,
            offsets,
            "A mask has one true-or-false value per member of the list it picks from",
        ));
    }
    let base = offsets.first().copied().unwrap_or(0);
    let end = offsets.last().copied().unwrap_or(0);
    let bools: Vec<bool> = marks[base..end].iter().map(|&m| m != 0).collect();
    let sel = hep_columns::lists::select_mask(offsets, &bools);
    Ok(Array::of_lists(
        sel.offsets,
        values.take(&sel.global_indices),
    ))
}

/// Each member's position in its event's list, counting from 0.
pub(crate) fn index(array: &Array) -> Result<Array> {
    let (offsets, _) = lists(array, "index")?;
    let idx = hep_columns::lists::local_index(offsets);
    let positions = idx.values.into_iter().map(|at| at as i64).collect();
    Ok(Array::of_lists(
        idx.offsets,
        Values::whole(Kind::I8, positions),
    ))
}

/// For each member of a list, whether its position appears in the event's list of positions.
pub(crate) fn listed(array: &Array, positions: &Array) -> Result<Array> {
    let (offsets, _) = lists(array, "listed")?;
    let (others, named) = lists(positions, "listed's positions")?;
    if offsets.len() != others.len() {
        return Err(problem("listed needs two lists over the same events"));
    }
    let wanted = whole_positions(named, "listed")?;
    let mut marks = Vec::with_capacity(offsets[offsets.len() - 1]);
    for event in 0..offsets.len() - 1 {
        let here: Vec<i128> = (others[event]..others[event + 1])
            .map(|at| named.kind.widen(wanted[at]))
            .collect();
        marks.extend(
            (0..offsets[event + 1] - offsets[event]).map(|at| here.contains(&(at as i128)) as i64),
        );
    }
    Ok(Array::Object {
        offsets: offsets.clone(),
        values: Values::whole(Kind::B1, marks),
    })
}

/// The whole numbers of a list of positions, or why it holds none: `what` names the function.
fn whole_positions<'a>(positions: &'a Values, what: &str) -> Result<&'a [i64]> {
    match (&positions.store, positions.kind) {
        (_, Kind::B1) => Err(problem(format!(
            "{what} needs positions, not true-or-false values; use values[mask] to keep members"
        ))),
        (Store::Whole(held), _) => Ok(held),
        (Store::Float(_), kind) => Err(problem(format!(
            "{what} needs whole-number positions, counting from 0, not {}",
            kind.name()
        ))),
    }
}

/// One list per event, as its offsets and values.
type List<'a> = (&'a Arc<Vec<usize>>, &'a Values);

/// The eta and phi of two lists over the same events, for the operations between them.
fn two_lists<'a>(arguments: &'a [Array], what: &str) -> Result<[List<'a>; 4]> {
    let (offsets, eta) = lists(&arguments[0], what)?;
    let (phi_offsets, phi) = lists(&arguments[1], what)?;
    let (others, other_eta) = lists(&arguments[2], what)?;
    let (other_phi_offsets, other_phi) = lists(&arguments[3], what)?;
    if offsets.len() != others.len() {
        return Err(problem(format!(
            "{what} needs eta and phi of two lists over the same events"
        )));
    }
    if offsets != phi_offsets {
        return Err(unlike(
            offsets,
            phi_offsets,
            &format!("{what} needs the eta and phi of one list, member by member"),
        ));
    }
    if others != other_phi_offsets {
        return Err(unlike(
            others,
            other_phi_offsets,
            &format!("{what} needs the eta and phi of the other list, member by member"),
        ));
    }
    Ok([
        (offsets, eta),
        (phi_offsets, phi),
        (others, other_eta),
        (other_phi_offsets, other_phi),
    ])
}

/// For each member of one list, its delta R to the `rank`-th nearest (or farthest) member of
/// another list of the same event, or with `position` that member's place in its list; a
/// fifth argument is used where there is no such member, otherwise infinity for a distance
/// and -1 for a position.
pub(crate) fn ranked(
    arguments: &[Array],
    rank: usize,
    farthest: bool,
    position: bool,
    what: &str,
) -> Result<Array> {
    let [(offsets, eta), (_, phi), (others, other_eta), (_, other_phi)] =
        two_lists(arguments, what)?;
    let (eta_f, phi_f, other_eta_f, other_phi_f) = (
        eta.as_floats(),
        phi.as_floats(),
        other_eta.as_floats(),
        other_phi.as_floats(),
    );
    let ranked = if farthest {
        hep_columns::tables::ranked_farthest
    } else {
        hep_columns::tables::ranked_nearest
    };
    let found = ranked(
        offsets,
        &eta_f,
        &phi_f,
        others,
        &other_eta_f,
        &other_phi_f,
        rank,
    );
    let values = if position {
        let picks: Vec<Option<usize>> = found.values.iter().map(|f| f.map(|m| m.index)).collect();
        let otherwise = Array::Constant(Constant::Whole(-1));
        positions_or(&picks, arguments.get(4).unwrap_or(&otherwise), what)?
    } else {
        let kind = float_kind(&[eta, phi, other_eta, other_phi]);
        let distances: Vec<Option<f64>> =
            found.values.iter().map(|f| f.map(|m| m.delta_r)).collect();
        let otherwise = Array::Constant(Constant::Float(f64::INFINITY));
        floats_or(
            &distances,
            kind,
            arguments.get(4).unwrap_or(&otherwise),
            what,
        )?
    };
    Ok(Array::of_lists(found.offsets, values))
}

/// Per-event particle four-vector columns converted to `f64` slices for `hep-columns` kernels.
struct Particles<'a> {
    offsets: &'a Arc<Vec<usize>>,
    /// Promoted floating-point output kind (`f4` or `f8`).
    kind: Kind,
    pt: Cow<'a, [f64]>,
    eta: Cow<'a, [f64]>,
    phi: Cow<'a, [f64]>,
    /// Optional mass column (`None` treats particles as massless).
    mass: Option<Cow<'a, [f64]>>,
}

/// Extract aligned `(pt, eta, phi[, mass])` jagged lists for kinematic functions.
fn particles<'a>(arguments: &'a [Array], what: &str) -> Result<Particles<'a>> {
    let (offsets, pt) = lists(&arguments[0], what)?;
    let mut held = vec![pt];
    for argument in &arguments[1..] {
        let (own, values) = lists(argument, what)?;
        if own != offsets {
            return Err(unlike(
                offsets,
                own,
                &format!(
                    "{what} needs pt, eta, phi, and any mass of the same list, member by member"
                ),
            ));
        }
        held.push(values);
    }
    Ok(Particles {
        offsets,
        kind: float_kind(&held),
        pt: held[0].as_floats(),
        eta: held[1].as_floats(),
        phi: held[2].as_floats(),
        mass: held.get(3).map(|mass| mass.as_floats()),
    })
}

/// Round `f64` outputs once to `kind` and wrap them in [`Values`].
fn rounded_to(kind: Kind, mut values: Vec<f64>) -> Values {
    if kind != Kind::F8 {
        for value in &mut values {
            *value = kind.round(*value);
        }
    }
    Values::float(kind, values)
}

/// Invariant mass of the vector sum of each event's particles (fused `hep-columns` kernel).
pub(crate) fn summed_mass(arguments: &[Array]) -> Result<Array> {
    let p = particles(arguments, "mass")?;
    let masses =
        hep_columns::vectors::mass_per_event(p.offsets, &p.pt, &p.eta, &p.phi, p.mass.as_deref());
    Ok(Array::Event(rounded_to(p.kind, masses)))
}

/// Compute observable `of` (`pt`, `eta`, `phi`, or `rapidity`) on the vector sum of each event's particles.
pub(crate) fn summed(arguments: &[Array], name: &str, of: fn(Momentum) -> f64) -> Result<Array> {
    let p = particles(arguments, name)?;
    let sums =
        hep_columns::vectors::sum_per_event(p.offsets, &p.pt, &p.eta, &p.phi, p.mass.as_deref());
    Ok(Array::Event(rounded_to(p.kind, sums.map(of).collect())))
}

/// Per-event pair limit: 65,536 pairs (a list of 362 elements produces 65,341 pairs).
pub(crate) const MOST_PAIRS: usize = 1 << 16;

/// Per-batch pair limit above which evaluation returns `Crowded` to trigger batch halving.
pub(crate) const RUN_PAIRS: usize = 1 << 26;

/// Return [`RUN_PAIRS`], or `RVR_RUN_PAIRS` in debug builds so tests can force batch splitting.
fn run_pairs() -> usize {
    #[cfg(debug_assertions)]
    if let Some(n) = std::env::var("RVR_RUN_PAIRS")
        .ok()
        .and_then(|n| n.parse().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    RUN_PAIRS
}

/// Validate per-event (`MOST_PAIRS`) and per-batch (`run_pairs`) pair limits before generating pairs.
fn check_pairs(offsets: &[usize], what: &str) -> Result<()> {
    let made = |members: usize| members * members.saturating_sub(1) / 2;
    if let Some(event) =
        (0..offsets.len() - 1).find(|&e| made(offsets[e + 1] - offsets[e]) > MOST_PAIRS)
    {
        let members = offsets[event + 1] - offsets[event];
        return Err(data(event, format!("{what} would produce {} pairs from this event's {members} elements, exceeding the per-event limit of {MOST_PAIRS}: filter elements first, e.g. `Jet_pt[Jet_pt > 30]`", made(members))));
    }
    let count = hep_columns::lists::pair_count(offsets);
    if count > run_pairs() && offsets.len() > 2 {
        #[cfg(debug_assertions)]
        if run_pairs() != RUN_PAIRS {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| eprintln!("rvr (debug): RVR_RUN_PAIRS: {count} pairs across {} events exceeds {limit}; splitting batch in halves", offsets.len() - 1, limit = run_pairs()));
        }
        return Err(crate::crowded(format!(
            "{what} would produce {count} pairs across this batch, exceeding the per-chunk limit"
        )));
    }
    Ok(())
}

/// The pairs of each event's list as positions into its values, enforcing `MOST_PAIRS` and `run_pairs`.
fn pairs_of(offsets: &[usize], what: &str) -> Result<hep_columns::Pairs> {
    check_pairs(offsets, what)?;
    Ok(hep_columns::lists::pairs(offsets))
}

/// For each pair of members of each event's list, the first member's value, or the second's.
pub(crate) fn pair_member(array: &Array, second: bool) -> Result<Array> {
    let what = if second { "pair_second" } else { "pair_first" };
    let (offsets, values) = lists(array, what)?;
    let pairs = pairs_of(offsets, what)?;
    let positions = if second { &pairs.second } else { &pairs.first };
    let values = values.take(positions);
    Ok(Array::of_lists(pairs.offsets, values))
}

/// The invariant mass of each pair of particles in each event's list (fused `hep-columns` kernel).
pub(crate) fn pair_mass(arguments: &[Array]) -> Result<Array> {
    let p = particles(arguments, "pair_mass")?;
    check_pairs(p.offsets, "pair_mass")?;
    let masses =
        hep_columns::vectors::pair_masses(p.offsets, &p.pt, &p.eta, &p.phi, p.mass.as_deref());
    Ok(Array::of_lists(
        masses.offsets,
        rounded_to(p.kind, masses.values),
    ))
}

/// What `of` measures of each pair of particles in each event's list added together (fused `hep-columns` kernel).
pub(crate) fn pair_summed(
    arguments: &[Array],
    name: &str,
    of: fn(Momentum) -> f64,
) -> Result<Array> {
    let p = particles(arguments, name)?;
    check_pairs(p.offsets, name)?;
    let sums = hep_columns::vectors::pair_sums(p.offsets, &p.pt, &p.eta, &p.phi, p.mass.as_deref());
    let measured = sums.values.into_iter().map(of).collect();
    Ok(Array::of_lists(sums.offsets, rounded_to(p.kind, measured)))
}

/// The delta R between the two members of each pair of each event's list.
pub(crate) fn pair_dr(eta: &Array, phi: &Array) -> Result<Array> {
    let (offsets, eta) = lists(eta, "pair_dr")?;
    let (phi_offsets, phi) = lists(phi, "pair_dr")?;
    if offsets != phi_offsets {
        return Err(unlike(
            offsets,
            phi_offsets,
            "pair_dr needs the eta and phi of one list, member by member",
        ));
    }
    let pairs = pairs_of(offsets, "pair_dr")?;
    let kind = float_kind(&[eta, phi]);
    let (eta, phi) = (eta.as_floats(), phi.as_floats());
    let distances = pairs.first.iter().zip(&pairs.second).map(|(a, b)| {
        kind.round(hep_columns::angles::delta_r(
            eta[*a], phi[*a], eta[*b], phi[*b],
        ))
    });
    let distances = Values::float(kind, distances.collect());
    Ok(Array::of_lists(pairs.offsets, distances))
}

/// The position in each event's list of its least member (or greatest), counting from 0, or
/// `otherwise` where the list is empty.
pub(crate) fn extreme_at(array: &Array, otherwise: &Array, greatest: bool) -> Result<Array> {
    let what = if greatest {
        "greatest_index"
    } else {
        "least_index"
    };
    let (offsets, values) = lists(array, what)?;
    let picks = in_own_numbers!(values, |held| if greatest {
        hep_columns::reduce::argmax(offsets, held)
    } else {
        hep_columns::reduce::argmin(offsets, held)
    });
    Ok(Array::Event(positions_or(&picks, otherwise, what)?))
}

/// Each event's list in ascending order of value (or descending): the members themselves, or
/// with `positions` their positions counting from 0.
pub(crate) fn order(array: &Array, descending: bool, positions: bool) -> Result<Array> {
    let what = if positions { "order" } else { "sorted" };
    let (offsets, values) = lists(array, what)?;
    if positions {
        let ordered = in_own_numbers!(values, |held| if descending {
            hep_columns::lists::argsort_desc(offsets, held)
        } else {
            hep_columns::lists::argsort_asc(offsets, held)
        });
        let positions = ordered.local_indices.into_iter().map(|at| at as i64);
        let positions = Values::whole(Kind::I8, positions.collect());
        return Ok(Array::of_lists(ordered.offsets, positions));
    }
    Ok(match &values.store {
        Store::Float(held) => {
            let sorted = sorted(offsets, held, descending);
            Array::of_lists(sorted.offsets, Values::float(values.kind, sorted.values))
        }
        Store::Whole(bits) if values.kind == Kind::U8 => {
            let unsigned: Vec<u64> = bits.iter().map(|&v| v as u64).collect();
            let sorted = sorted(offsets, &unsigned, descending);
            let bits = sorted.values.into_iter().map(|v| v as i64).collect();
            Array::of_lists(sorted.offsets, Values::whole(Kind::U8, bits))
        }
        Store::Whole(held) => {
            let sorted = sorted(offsets, held, descending);
            Array::of_lists(sorted.offsets, Values::whole(values.kind, sorted.values))
        }
    })
}

/// Sort each event's jagged list in ascending or descending order.
fn sorted<T: PartialOrd + Copy>(
    offsets: &[usize],
    held: &[T],
    descending: bool,
) -> hep_columns::Jagged<T> {
    if descending {
        hep_columns::lists::sort_desc(offsets, held)
    } else {
        hep_columns::lists::sort_asc(offsets, held)
    }
}

/// For each event, the members of a list at each of a list of positions, or `otherwise` where
/// a position is negative or past the end of the list.
pub(crate) fn take(array: &Array, positions: &Array, otherwise: &Array) -> Result<Array> {
    let (offsets, values) = lists(array, "take")?;
    let (position_offsets, wanted) = lists(positions, "take's positions")?;
    if offsets.len() != position_offsets.len() {
        return Err(problem(
            "take needs a list and positions over the same events",
        ));
    }
    // A u8 position past the largest i8 is held as a negative number: past the end either way.
    let held = whole_positions(wanted, "take")?;
    let taken = hep_columns::lists::take_indices(offsets, position_offsets, held);
    let values = filled(values, &taken.values, otherwise, "take")?;
    Ok(Array::of_lists(taken.offsets, values))
}

/// For each event, the members of several lists one after another, in the order given, in the
/// kind they combine in.
pub(crate) fn join(arguments: &[Array]) -> Result<Array> {
    let lists = arguments
        .iter()
        .map(|argument| lists(argument, "join"))
        .collect::<Result<Vec<_>>>()?;
    let kind = lists
        .iter()
        .map(|(_, values)| values.kind)
        .reduce(Kind::with)
        .ok_or_else(|| problem("join needs two lists or more"))?;
    // Each list in that kind (itself when it is already): floats or whole numbers, as it holds.
    let cast: Vec<Values> = lists
        .iter()
        .map(|(_, values)| values.convert(kind))
        .collect::<Result<_>>()?;
    let offsets = lists.iter().map(|(offsets, _)| offsets.as_slice());
    let joined = if kind.float() {
        let parts: Option<Vec<(&[usize], &[f64])>> = offsets
            .zip(&cast)
            .map(|(o, v)| v.floats().map(|held| (o, held)))
            .collect();
        parts
            .and_then(|parts| hep_columns::lists::join(&parts))
            .map(|j| (j.offsets, Values::float(kind, j.values)))
    } else {
        let parts: Option<Vec<(&[usize], &[i64])>> = offsets
            .zip(&cast)
            .map(|(o, v)| v.wholes().map(|held| (o, held)))
            .collect();
        parts
            .and_then(|parts| hep_columns::lists::join(&parts))
            .map(|j| (j.offsets, Values::whole(kind, j.values)))
    };
    let (offsets, values) =
        joined.ok_or_else(|| problem("join needs lists over the same events"))?;
    Ok(Array::of_lists(offsets, values))
}

/// Azimuthal separation `delta_phi(a, b)`, dispatching to `hep-columns` vectorized kernels when shapes align.
pub(crate) fn delta_phi(a: &Array, b: &Array) -> Result<Array> {
    match (a, b) {
        (Array::Event(av), Array::Event(bv)) if av.len() == bv.len() => {
            let kind = float_kind(&[av, bv]);
            let (af, bf) = (av.as_floats(), bv.as_floats());
            let out = hep_columns::angles::delta_phi_slice(&af, &bf);
            Ok(Array::Event(rounded_to(kind, out)))
        }
        (
            Array::Object {
                offsets: ao,
                values: av,
            },
            Array::Object {
                offsets: bo,
                values: bv,
            },
        ) if ao == bo => {
            let kind = float_kind(&[av, bv]);
            let base = ao.first().copied().unwrap_or(0);
            let end = ao.last().copied().unwrap_or(0);
            let (af, bf) = (av.as_floats(), bv.as_floats());
            let out = rounded_to(
                kind,
                hep_columns::angles::delta_phi_slice(&af[base..end], &bf[base..end]),
            );
            if base == 0 {
                Ok(Array::laid_out(Some(ao), out))
            } else {
                Ok(Array::of_lists(ao.iter().map(|&o| o - base).collect(), out))
            }
        }
        (
            Array::Object {
                offsets,
                values: obj,
            },
            Array::Event(ev),
        ) if offsets.len() == ev.len() + 1 => {
            let kind = float_kind(&[obj, ev]);
            let (of, ef) = (obj.as_floats(), ev.as_floats());
            let out = hep_columns::angles::delta_phi_to_event(offsets, &of, &ef);
            Ok(Array::of_lists(out.offsets, rounded_to(kind, out.values)))
        }
        _ => formula(&[a, b], "delta_phi", |v| {
            hep_columns::angles::delta_phi(v[0], v[1])
        }),
    }
}

/// Angular separation `delta_r(eta1, phi1, eta2, phi2)`, dispatching to `hep-columns` vectorized kernels when shapes align.
pub(crate) fn delta_r(eta1: &Array, phi1: &Array, eta2: &Array, phi2: &Array) -> Result<Array> {
    match (eta1, phi1, eta2, phi2) {
        (Array::Event(e1), Array::Event(p1), Array::Event(e2), Array::Event(p2))
            if e1.len() == p1.len() && e1.len() == e2.len() && e1.len() == p2.len() =>
        {
            let kind = float_kind(&[e1, p1, e2, p2]);
            let (e1f, p1f, e2f, p2f) = (
                e1.as_floats(),
                p1.as_floats(),
                e2.as_floats(),
                p2.as_floats(),
            );
            let out = hep_columns::angles::delta_r_slice(&e1f, &p1f, &e2f, &p2f);
            Ok(Array::Event(rounded_to(kind, out)))
        }
        (
            Array::Object {
                offsets: o1,
                values: e1,
            },
            Array::Object {
                offsets: o2,
                values: p1,
            },
            Array::Object {
                offsets: o3,
                values: e2,
            },
            Array::Object {
                offsets: o4,
                values: p2,
            },
        ) if o1 == o2 && o1 == o3 && o1 == o4 => {
            let kind = float_kind(&[e1, p1, e2, p2]);
            let base = o1.first().copied().unwrap_or(0);
            let end = o1.last().copied().unwrap_or(0);
            let (e1f, p1f, e2f, p2f) = (
                e1.as_floats(),
                p1.as_floats(),
                e2.as_floats(),
                p2.as_floats(),
            );
            let out = rounded_to(
                kind,
                hep_columns::angles::delta_r_slice(
                    &e1f[base..end],
                    &p1f[base..end],
                    &e2f[base..end],
                    &p2f[base..end],
                ),
            );
            if base == 0 {
                Ok(Array::laid_out(Some(o1), out))
            } else {
                Ok(Array::of_lists(o1.iter().map(|&o| o - base).collect(), out))
            }
        }
        (
            Array::Object {
                offsets: o1,
                values: e1,
            },
            Array::Object {
                offsets: o2,
                values: p1,
            },
            Array::Event(e2),
            Array::Event(p2),
        ) if o1 == o2 && o1.len() == e2.len() + 1 && e2.len() == p2.len() => {
            let kind = float_kind(&[e1, p1, e2, p2]);
            let (e1f, p1f, e2f, p2f) = (
                e1.as_floats(),
                p1.as_floats(),
                e2.as_floats(),
                p2.as_floats(),
            );
            let out = hep_columns::angles::delta_r_to_event(o1, &e1f, &p1f, &e2f, &p2f);
            Ok(Array::of_lists(out.offsets, rounded_to(kind, out.values)))
        }
        _ => formula(&[eta1, phi1, eta2, phi2], "delta_r", |v| {
            hep_columns::angles::delta_r(v[0], v[1], v[2], v[3])
        }),
    }
}

/// Apply `function` elementwise over `arrays` in `f64`, broadcasting scalars and per-event arrays
/// to match any jagged argument and rounding once to the promoted float kind.
pub(crate) fn formula(
    arrays: &[&Array],
    what: &str,
    function: impl Fn(&[f64]) -> f64,
) -> Result<Array> {
    let offsets = arrays.iter().find_map(|array| array.offsets());
    let columns: Vec<&Values> = arrays.iter().filter_map(|array| array.values()).collect();
    let mut kind = float_kind(&columns);
    for array in arrays {
        if let Array::Constant(constant) = array {
            kind = constant.beside(kind)?.with(kind);
        }
    }
    let Some(events) = arrays.iter().find_map(|array| array.events()) else {
        let values: Vec<f64> = arrays
            .iter()
            .map(|array| match array {
                Array::Constant(constant) => constant.alone(1).map(|held| held.number(0)),
                _ => unreachable!("no events means every argument is a constant"),
            })
            .collect::<Result<_>>()?;
        return Ok(Array::Constant(Constant::Float(function(&values))));
    };
    let laid_values: Vec<Values> = arrays
        .iter()
        .map(|array| laid(array, Kind::F8, events, offsets, what))
        .collect::<Result<_>>()?;
    let laid: Vec<_> = laid_values.iter().map(Values::as_floats).collect();
    let count = laid.first().map_or(0, |slice| slice.len());
    let mut at = vec![0.0; arrays.len()];
    let values = (0..count).map(|index| {
        for (slot, column) in at.iter_mut().zip(&laid) {
            *slot = column[index];
        }
        kind.round(function(&at))
    });
    let values = Values::float(kind, values.collect());
    Ok(Array::laid_out(offsets, values))
}

/// A bit operation on whole numbers with a fixed second value, value by value, keeping the kind.
pub(crate) fn bits(
    array: &Array,
    amount: &Array,
    what: &str,
    function: impl Fn(i64, i64, bool) -> i64,
) -> Result<Array> {
    let amount = match amount {
        Array::Constant(Constant::Whole(amount)) => amount,
        Array::Constant(Constant::Missing(key)) => {
            return Err(lacking(key, &format!("the second value of {what}")))
        }
        _ => {
            return Err(problem(format!(
                "{what} needs a fixed whole number, the same for every event, as its second value"
            )))
        }
    };
    let apply = |values: &Values| match &values.store {
        Store::Whole(_) if values.kind == Kind::B1 => Err(problem(format!(
            "{what} needs whole numbers, not true-or-false values"
        ))),
        Store::Whole(held) => {
            // The second value must be one the column's kind can hold, as NumPy requires.
            Constant::Whole(*amount).beside(values.kind)?;
            Ok(Values::whole(
                values.kind,
                held.iter()
                    .map(|v| {
                        values
                            .kind
                            .wrap(function(*v, *amount, values.kind.unsigned()))
                    })
                    .collect(),
            ))
        }
        Store::Float(_) => Err(problem(format!(
            "{what} needs whole numbers, not {}",
            values.kind.name()
        ))),
    };
    let fixed = |constant: &Constant| match constant {
        Constant::Whole(value) => Ok(Array::Constant(Constant::Whole(function(
            *value, *amount, false,
        )))),
        Constant::Missing(key) => Err(lacking(key, &format!("a whole number in {what}"))),
        _ => Err(problem(format!("{what} needs whole numbers"))),
    };
    array.map_values(fixed, apply)
}

/// Lay an array out over a shape: per event, or per member when `offsets` is given.
fn laid(
    array: &Array,
    kind: Kind,
    events: usize,
    offsets: Option<&Arc<Vec<usize>>>,
    what: &str,
) -> Result<Values> {
    if array.events().is_some_and(|own| own != events)
        || offsets.is_some_and(|offsets| offsets.len() != events + 1)
    {
        return Err(problem(format!(
            "The parts of {what} do not cover the same events"
        )));
    }
    let members = offsets.map_or(events, |offsets| offsets[events]);
    match (array, offsets) {
        (Array::Constant(constant), _) => {
            constant.beside(kind)?;
            constant.repeat(kind, members)
        }
        (Array::Event(values), None) => values.convert(kind),
        (Array::Event(values), Some(offsets)) => Array::spread(values, offsets).convert(kind),
        (
            Array::Object {
                offsets: own,
                values,
            },
            Some(offsets),
        ) if own == offsets => values.convert(kind),
        (Array::Object { offsets: own, .. }, Some(offsets)) => Err(unlike(
            offsets,
            own,
            &format!("The lists of {what} are taken member by member"),
        )),
        _ => Err(problem(format!(
            "The parts of {what} do not cover the same events and members"
        ))),
    }
}

/// Choose, value by value, from `yes` where the condition is true and from `no` elsewhere; the
/// condition is a true-or-false value.
pub(crate) fn choose(condition: &Array, yes: &Array, no: &Array) -> Result<Array> {
    match condition {
        Array::Constant(Constant::Missing(key)) => return Err(lacking(key, "the condition of if")),
        Array::Constant(Constant::Text(text)) => {
            return Err(problem(format!(
                "if's condition needs a true-or-false value, not the text {text:?}"
            )))
        }
        Array::Constant(_) => return Err(not_truth("if's condition", "a fixed value")),
        Array::Event(values) | Array::Object { values, .. } if values.kind != Kind::B1 => {
            return Err(not_truth("if's condition", values.kind.name()))
        }
        _ => {}
    }
    let parts = [condition, yes, no];
    let offsets = parts.iter().find_map(|part| part.offsets());
    let events = condition.events().unwrap_or(0);
    let kind_of = |array: &Array| array.values().map(|values| values.kind);
    let kind = match (kind_of(yes), kind_of(no), yes, no) {
        (Some(a), Some(b), ..) => a.with(b),
        (Some(a), None, _, Array::Constant(c)) | (None, Some(a), Array::Constant(c), _) => {
            c.beside(a)?.with(a)
        }
        (None, None, Array::Constant(a), Array::Constant(b)) => {
            together(&a.alone(1)?, &b.alone(1)?)?.0.kind
        }
        _ => unreachable!("an array without a kind is a constant"),
    };
    let marks = laid(condition, Kind::B1, events, offsets, "an if")?;
    let marks = marks.truths("if")?;
    let (yes, no) = (
        laid(yes, kind, events, offsets, "an if")?,
        laid(no, kind, events, offsets, "an if")?,
    );
    let pick = |at: usize| marks[at] != 0;
    let values = match (&yes.store, &no.store) {
        (Store::Float(a), Store::Float(b)) => Values::float(
            kind,
            (0..marks.len())
                .map(|at| if pick(at) { a[at] } else { b[at] })
                .collect(),
        ),
        (Store::Whole(a), Store::Whole(b)) => Values::whole(
            kind,
            (0..marks.len())
                .map(|at| if pick(at) { a[at] } else { b[at] })
                .collect(),
        ),
        _ => unreachable!("one kind"),
    };
    Ok(Array::laid_out(offsets, values))
}

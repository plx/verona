//! Check declarations, generic proofs and the privacy matrix (#1055).

#![cfg(test)]

use verona_log::{
    CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, Visible,
    policy::{
        Capabilities, Classification, Correlate, Decision, Fixed, Inherit, Keep, Mask, Permits,
        Private, Public, Request, Rules, Sensitive, SensitiveMask, Strategy, Visibility,
        WithReason,
    },
};

fn classes() -> impl Iterator<Item = Classification> {
    [
        Visibility::Public,
        Visibility::Private,
        Visibility::Sensitive,
    ]
    .into_iter()
    .flat_map(|visibility| {
        [Strategy::Mask, Strategy::Fixed, Strategy::Correlate].map(|strategy| Classification {
            visibility,
            strategy,
        })
    })
}

// Independent statement of the design. Neither the generated transition
// table nor the solver's bounds are used to build expected results.
fn expected(
    from: Classification,
    to: Classification,
    caps: Capabilities,
    reason: bool,
    development: bool,
) -> Option<Decision> {
    for strategy in [from.strategy, to.strategy] {
        match strategy {
            Strategy::Fixed if !caps.placeholder => return None,
            Strategy::Correlate if !caps.correlation => return None,
            Strategy::Mask | Strategy::Fixed | Strategy::Correlate => {}
        }
    }
    if from.visibility == Visibility::Sensitive && to.visibility != Visibility::Sensitive {
        return None;
    }
    let promotes = from.visibility == Visibility::Private && to.visibility == Visibility::Public;
    let informs = from.strategy != to.strategy && to.strategy != Strategy::Mask;
    if !reason && (promotes || informs) {
        return None;
    }
    if to.visibility == Visibility::Sensitive
        || (!development && to.visibility == Visibility::Private)
    {
        Some(Decision::Hidden(to.strategy))
    } else {
        Some(Decision::Visible)
    }
}

#[test]
fn every_visibility_strategy_reason_capability_and_context() {
    let mut totals = [0; 5];
    for from in classes() {
        for to in classes() {
            for flags in 0_u8..16 {
                let caps = Capabilities {
                    placeholder: flags & 1 != 0,
                    correlation: flags & 2 != 0,
                };
                let reason = flags & 4 != 0;
                let development = flags & 8 != 0;
                let decision = from.resolve(to, caps, reason, development);
                assert_eq!(
                    decision,
                    expected(from, to, caps, reason, development),
                    "{from:?} to {to:?}, {caps:?}, reason={reason}, development={development}"
                );
                let index = match decision {
                    None => 0,
                    Some(Decision::Visible) => 1,
                    Some(Decision::Hidden(Strategy::Mask)) => 2,
                    Some(Decision::Hidden(Strategy::Fixed)) => 3,
                    Some(Decision::Hidden(Strategy::Correlate)) => 4,
                };
                totals[index] += 1;
            }
        }
    }
    assert_eq!(totals, [900, 156, 128, 56, 56]);
    assert_eq!(totals.iter().sum::<usize>(), 1_296);
}

struct Account;

impl Loggable for Account {
    type Policy = Rules<Private, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("policy resolution may not read the value")
    }
}

impl Placeholder for Account {
    const PLACEHOLDER: &'static str = "<account>";
}

impl CorrelationInput for Account {
    const DOMAIN: &'static str = "test/account/v1";

    fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
        panic!("policy resolution may not invoke the encoder")
    }
}

fn approved<T: Loggable + ?Sized, R>() -> Classification
where
    T::Policy: Permits<T, R>,
{
    <T::Policy as Permits<T, R>>::CLASS
}

fn generic<T: Loggable + ?Sized>() -> [Classification; 2] {
    [approved::<T, Inherit>(), approved::<T, SensitiveMask>()]
}

#[test]
fn borrowing_and_aliases_keep_both_defaults_and_full_masking() {
    type Alias = Account;
    let expected = [
        Classification {
            visibility: Visibility::Private,
            strategy: Strategy::Correlate,
        },
        Classification {
            visibility: Visibility::Sensitive,
            strategy: Strategy::Mask,
        },
    ];
    assert_eq!(generic::<Alias>(), expected);
    assert_eq!(generic::<&Alias>(), expected);
    assert_eq!(generic::<&&mut Alias>(), expected);
    assert_eq!(<&Alias>::DOMAIN, Account::DOMAIN);
    assert_eq!(<&mut Alias>::PLACEHOLDER, Account::PLACEHOLDER);
}

#[test]
fn changes_check_each_axis_independently_and_preserve_the_other() {
    type Promotion = Request<Public, Keep, WithReason>;
    type Substitute = Request<Keep, Fixed, WithReason>;
    type HideButLink = Request<Sensitive, Correlate>;
    let promotion = approved::<&Account, Promotion>();
    assert_eq!(promotion.visibility, Visibility::Public);
    assert_eq!(promotion.strategy, Strategy::Correlate);
    let alternate = approved::<Account, Substitute>();
    assert_eq!(alternate.visibility, Visibility::Private);
    assert_eq!(alternate.strategy, Strategy::Fixed);
    let hidden = approved::<Account, HideButLink>();
    assert_eq!(hidden.visibility, Visibility::Sensitive);
    assert_eq!(hidden.strategy, Strategy::Correlate);
    assert_eq!(
        approved::<Account, Request<Keep, Mask>>().strategy,
        Strategy::Mask
    );
}

struct Hidden(Account);

impl Loggable for Hidden {
    type Policy = <<Account as Loggable>::Policy as Permits<Account, SensitiveMask>>::Applied;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.0.write_visible(out)
    }
}

#[test]
fn the_applied_policy_becomes_the_wrappers_declaration() {
    assert_eq!(
        generic::<&Hidden>(),
        [approved::<Account, SensitiveMask>(); 2]
    );
}

//! The pre-trade gate: `allow(intent, ctx) -> Decision`, called BEFORE any signing.
//! Ported 1:1 from products/hl-agent/src/guardrail.rs (product's week-1 stub) so the
//! engine swap is drop-in: same field names, same rejection order, same reasons.
use serde::{Deserialize, Serialize};

use crate::config::GuardrailConfig;

/// One order the agent wants to place.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderIntent {
    pub coin: String,
    pub is_buy: bool,
    /// Base-asset size (coin units), same convention as the exchange.
    pub size: f64,
    /// None = market (the caller fills at mark); Some = limit price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_price: Option<f64>,
    #[serde(default)]
    pub reduce_only: bool,
    /// Caller-supplied correlation id, echoed back untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_id: Option<String>,
}

/// Everything the gate needs that does not come from config or intent.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    /// Wall clock in ms since epoch (UTC). Injected, never read from the system here.
    pub now_ms: i64,
    /// Current mark price for `intent.coin`, if known (None => no notional/leverage
    /// checks that need a price; the order is still tripwire/rate-limit/loss checked).
    pub mark: Option<f64>,
    /// Current |position| notional for `intent.coin`, if known (None => the caller
    /// applies the position cap itself, as product's simulator does pre-swap).
    pub position_notional: Option<f64>,
    /// The SAME position with its SIGN (long > 0, short < 0) when the caller knows it.
    /// Without the sign, a sell against a SHORT reads as a "reduction" and the position
    /// cap switches off for the order that doubles the short (critic round 4, 2026-11-09).
    /// None => sign unknown; the absolute branch is used (conservative for longs only).
    pub position_signed: Option<f64>,
}

impl Ctx {
    /// Product-stub-compatible 2-field context (position cap enforced by caller).
    pub fn simple(now_ms: i64, mark: Option<f64>) -> Self {
        Self { now_ms, mark, position_notional: None, position_signed: None }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Reject { reason: String },
}

impl Decision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow)
    }

    /// Rejection reason, empty string when allowed.
    pub fn rejected_reason(&self) -> &str {
        match self {
            Decision::Allow => "",
            Decision::Reject { reason } => reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Sig {
    coin: String,
    side: u8, // 1 buy, 0 sell
    /// Price bucket: 3 significant digits (~0.1% steps) — a retry chasing the book by a tick is still "near-identical".
    price_bucket: u64,
    /// Size bucket: 2 significant digits (~7% steps).
    size_bucket: u64,
}

/// Round `v` to `digits` significant digits as an integer bucket (None for
/// non-finite / non-positive input — such orders are rejected before this runs).
pub fn bucket(v: f64, digits: u32) -> Option<u64> {
    if !(v.is_finite()) || v <= 0.0 {
        return None;
    }
    let mag = v.abs().log10().floor() as i32;
    let scale = 10f64.powi(digits as i32 - 1 - mag);
    Some((v * scale).round() as u64)
}

/// Stateful gate. Sliding-window bookkeeping is internal; Ctx carries the clock.
#[derive(Debug)]
pub struct Guardrail {
    pub cfg: GuardrailConfig,
    window: Vec<(i64, Sig)>,
    call_times: Vec<i64>,
    day: i64,
    realized_pnl_today_usd: f64,
}

impl Guardrail {
    pub fn new(cfg: GuardrailConfig) -> Self {
        Self { cfg, window: Vec::new(), call_times: Vec::new(), day: 0, realized_pnl_today_usd: 0.0 }
    }

    /// UTC day rollover (epoch days). Callers may call freely; cheap.
    pub fn on_clock(&mut self, now_ms: i64) {
        let day = now_ms.div_euclid(86_400_000);
        if day != self.day {
            self.day = day;
            self.realized_pnl_today_usd = 0.0;
        }
    }

    /// Feed a realized PnL (USD) from a fill; negative values move toward the daily cap.
    /// Non-finite PnL is ignored (it must never advance or block the cap).
    pub fn record_realized_pnl(&mut self, pnl_usd: f64, now_ms: i64) {
        self.on_clock(now_ms);
        if pnl_usd.is_finite() {
            self.realized_pnl_today_usd += pnl_usd;
        }
    }

    pub fn realized_pnl_today(&self) -> f64 {
        self.realized_pnl_today_usd
    }

    /// REPLACE today's realized PnL with an authoritative figure from the venue.
    /// Use this (not `record_realized_pnl`) when re-reading the source of truth: the
    /// venue's number already contains every earlier call, so accumulating it twice
    /// would inflate the daily loss and block orders that should be allowed.
    pub fn set_realized_pnl_today(&mut self, pnl_usd: f64, now_ms: i64) {
        self.on_clock(now_ms);
        if pnl_usd.is_finite() {
            self.realized_pnl_today_usd = pnl_usd;
        }
    }

    /// The pre-trade gate. Rejection order: intent sanity -> daily loss -> rate limit ->
    /// loop tripwire -> price caps. An ALLOWED intent is recorded in both windows.
    pub fn allow(&mut self, intent: &OrderIntent, ctx: Ctx) -> Decision {
        self.on_clock(ctx.now_ms);

        // 0) sanity of the intent itself
        if intent.coin.is_empty() {
            return Decision::Reject { reason: "empty coin".into() };
        }
        if !intent.size.is_finite() || intent.size <= 0.0 {
            return Decision::Reject { reason: format!("size must be finite and > 0, got {}", intent.size) };
        }
        if let Some(px) = intent.limit_price {
            if !px.is_finite() || px <= 0.0 {
                return Decision::Reject { reason: format!("limit_price must be finite and > 0, got {px}") };
            }
        }

        // 0b) daily loss cap (BEFORE the position cap, by design: on a blown day the
        //     loss cap is the rule that names why a risk-adding order is refused, and a
        //     stop-out must hear 'the day is over', not 'you are over the position
        //     cap'. The ALLOW SET is unchanged either way: an order must satisfy both.)
        //
        // The cap ends the trading day: once today's realized loss reaches it, no NEW
        // risk is taken. But it must never trap the account in the losing position it
        // is trying to stop out of, which is exactly the hole seiryu285 reported on
        // sryantrabot/hl-agent#1 (2026-11-10) and our own 11-11 answer admitted: "once
        // the cap trips the gate refuses further closes too". A close REDUCES risk, so
        // it is allowed through the cap (position cap, order/leverage caps, tripwire
        // and rate limit still apply below).
        //
        // What counts as a close is decided conservatively, never guessed:
        //   - `reduce_only` is the caller's explicit statement that this order only
        //     closes (the venue rejects it if there is nothing to reduce), so it is
        //     trusted; or
        //   - the SIGNED position is known and |position after| is strictly smaller,
        //     the same `shrinking` test the position cap uses.
        // Anything else (no position known, position growing, flipping sides) is
        // rejected exactly as before: silence is not consent.
        if self.realized_pnl_today_usd <= -self.cfg.daily_loss_cap_usd {
            let reduces_risk = intent.reduce_only
                || match (ctx.position_signed, ctx.position_notional, ctx.mark) {
                    (Some(before), Some(_), Some(mark))
                        if before.is_finite() && mark.is_finite() && mark > 0.0 =>
                    {
                        let signed_size = if intent.is_buy {
                            intent.size * mark
                        } else {
                            -(intent.size * mark)
                        };
                        let after = before + signed_size;
                        after.abs() < before.abs() - 1e-9
                    }
                    _ => false,
                };
            if !reduces_risk {
                return Decision::Reject {
                    reason: format!(
                        "daily loss cap hit: realized today {:.2} USD <= -{:.2} (only an order that reduces the position is allowed now)",
                        self.realized_pnl_today_usd, self.cfg.daily_loss_cap_usd
                    ),
                };
            }
        }

        // 0c) position cap when the caller knows the current position
        if let Some(pos) = ctx.position_notional {
            if !(pos.is_finite() && pos >= 0.0) {
                return Decision::Reject { reason: format!("position_notional must be finite and >= 0, got {pos}") };
            }
            let mark = match ctx.mark {
                Some(m) if m.is_finite() && m > 0.0 => m,
                _ => {
                    return Decision::Reject {
                        reason: "position cap check needs a finite positive mark when position_notional is supplied".into(),
                    }
                }
            };
            // The SIGNED position when the caller knows the side. `None` is NOT
            // "assume long": with |position| alone a sell against a short reads as a
            // reduction and the cap switches off (critic round 4), which is exactly the
            // hole this field closes. The engine cannot recover the side itself, so an
            // unknown side is a REJECT, never a guess (critic round 5, landmine).
            let signed_before = match ctx.position_signed {
                Some(s) if s.is_finite() => s,
                Some(s) => {
                    return Decision::Reject {
                        reason: format!("position_signed must be finite and signed (long > 0, short < 0), got {s}"),
                    }
                }
                None => {
                    return Decision::Reject {
                        reason: "position cap cannot judge the order: position_notional was supplied without position_signed (long > 0, short < 0), and an unknown side would switch the cap off for a sell against a short".into(),
                    }
                }
            };
            // The position cap is about EXPOSURE, which the venue itself measures at the
            // mark (its own position notional is szi*mark), so the position leg is priced
            // at the mark. Pricing it at a far-above-market limit instead invented a
            // "flip" that refused the user's own exit (critic round 5, probe 3/4). The
            // ORDER and LEVERAGE caps below still price at max(mark, limit), because a
            // limit order can PAY the limit.
            let signed_size = if intent.is_buy { intent.size * mark } else { -(intent.size * mark) };
            let after = signed_before + signed_size;
            // The cap is about the position AFTER the order. An order that shrinks
            // |position| can never breach it, so it is allowed even on an account that is
            // already above the cap (never block an exit); anything else is judged by
            // |position after|, which is what catches a flip and a short-doubling sell.
            let shrinking = after.abs() < signed_before.abs() - 1e-9;
            if after.abs() > self.cfg.max_position_notional_usd + 1e-9 && !shrinking {
                return Decision::Reject {
                    reason: format!(
                        "position cap: |position after| {:.2} USD > max_position_notional {:.2} (position {:.2} -> {:.2})",
                        after.abs(),
                        self.cfg.max_position_notional_usd,
                        signed_before,
                        after
                    ),
                };
            }
        }


        // 2) rate limit (rolling hour)
        self.call_times.retain(|t| *t > ctx.now_ms - 3_600_000);
        if self.call_times.len() >= self.cfg.max_calls_per_hour {
            return Decision::Reject {
                reason: format!(
                    "rate limit: {} order intents in the last hour (cap {})",
                    self.call_times.len(),
                    self.cfg.max_calls_per_hour
                ),
            };
        }

        // 3) loop tripwire (sliding window of near-identical actions)
        let price_ref = intent.limit_price.or(ctx.mark);
        let sig = Sig {
            coin: intent.coin.clone(),
            side: u8::from(intent.is_buy),
            price_bucket: price_ref.and_then(|p| bucket(p, 3)).unwrap_or(0),
            size_bucket: bucket(intent.size, 2).unwrap_or(0),
        };
        self.window.retain(|(t, _)| *t > ctx.now_ms - self.cfg.loop_window_seconds * 1000);
        let similar = self.window.iter().filter(|(_, s)| *s == sig).count();
        if similar >= self.cfg.max_similar_actions {
            let side = if intent.is_buy { "buy" } else { "sell" };
            return Decision::Reject {
                reason: format!(
                    "loop tripwire: {similar} near-identical {side} {coin} intents within {}s (cap {})",
                    self.cfg.loop_window_seconds,
                    self.cfg.max_similar_actions,
                    coin = intent.coin,
                ),
            };
        }

        // 4) price-dependent caps (need a mark)
        if let Some(mark) = ctx.mark {
            if !(mark.is_finite() && mark > 0.0) {
                return Decision::Reject { reason: format!("mark must be finite and > 0, got {mark}") };
            }
            // Priced at the WORST of the mark and the signed limit: a $500 order cap was
            // bypassable by signing a buy at limit 200_000 against a 2_000 mid (critic
            // round 4, item 3 — a limit/IoC price is the only protection the kit has).
            let px = match intent.limit_price {
                Some(l) if l.is_finite() && l > 0.0 => l.max(mark),
                _ => mark,
            };
            let notional = intent.size * px;
            // A gate-PROVEN close gets a budget of its own: the exposure it actually
            // closes (measured at the mark, the way the venue measures it) on top of the
            // ordinary order cap, and it skips the leverage cap, because closing cannot
            // raise leverage. This is the second half of the sryantrabot/hl-agent#1 fix:
            // the daily-loss hatch above lets a stop-out through the loss cap, and without
            // this the same close died here ("order notional 400.00 USD > cap 50.00").
            //
            // The proof is deliberately STRICTER than the loss-cap hatch, which trusts
            // `reduce_only` or a bare shrinking test. Here the SIGNED position must be
            // known, the order must sit on the OPPOSITE side, and its size at the mark
            // must not exceed the position: a flip, an add, a flat position and a
            // client-supplied `reduce_only` with no position read all get no credit and
            // face the caps exactly as before (critic 2026-11-14, rounds 3/4 reopened by
            // the loose version). Crediting only the closed slice — never the whole
            // position — is what stops a wild above-market limit on a big exit from
            // spending the position's worth on a book sweep.
            let closing_credit = proven_close_notional(intent, ctx, mark);
            let order_budget = self.cfg.max_order_notional_usd + closing_credit.unwrap_or(0.0);
            if notional > order_budget + 1e-9 {
                return Decision::Reject {
                    reason: match closing_credit {
                        Some(credit) => format!(
                            "order notional {notional:.2} USD > cap {:.2} + proved close {credit:.2} = {order_budget:.2}",
                            self.cfg.max_order_notional_usd
                        ),
                        None => format!(
                            "order notional {notional:.2} USD > cap {:.2}",
                            self.cfg.max_order_notional_usd
                        ),
                    },
                };
            }
            if closing_credit.is_none() {
                let max_notional = self.cfg.max_leverage * self.cfg.account_equity_usd;
                if notional > max_notional + 1e-9 {
                    return Decision::Reject {
                        reason: format!(
                            "order notional {notional:.2} USD > max_leverage {} x equity {:.2} = {max_notional:.2}",
                            self.cfg.max_leverage, self.cfg.account_equity_usd
                        ),
                    };
                }
            }
        }

        // record the accepted action
        self.call_times.push(ctx.now_ms);
        self.window.push((ctx.now_ms, sig));
        Decision::Allow
    }
}

/// The notional a PROVEN close may credit against `max_order_notional_usd`.
///
/// Some(closed) only when every one of these holds, otherwise None (silence is not
/// consent, and a guess here spends the account's safety budget):
///   * the caller supplied a finite SIGNED position (a `reduce_only` flag is a
///     client-supplied bool, so it proves nothing on its own here),
///   * the order sits on the OPPOSITE side of that position (a sell against a short,
///     or a buy against a long, would ADD risk),
///   * the order's size at the MARK does not exceed the position (one epsilon more
///     would flip the side, and a flip is new risk, not an exit).
///
/// The credit is the closed slice measured at the mark — the same way the venue
/// measures exposure — never the whole position: a close signed at a wild
/// above-market limit can then only spend the slice it closes plus the ordinary cap,
/// so it cannot sweep the book for the position's whole worth (critic 2026-11-14).
fn proven_close_notional(intent: &OrderIntent, ctx: Ctx, mark: f64) -> Option<f64> {
    let before = ctx.position_signed?;
    if !before.is_finite() || before == 0.0 {
        return None;
    }
    let opposite_side = if intent.is_buy { before < 0.0 } else { before > 0.0 };
    if !opposite_side {
        return None;
    }
    let closed = intent.size * mark;
    if !closed.is_finite() || closed <= 0.0 {
        return None;
    }
    if closed > before.abs() + 1e-9 {
        return None;
    }
    Some(closed)
}

#[cfg(test)]
mod close_credit_tests {
    //! Branch tests for the proven-close order budget (critic 2026-11-14): a close must
    //! never be blocked by the order or leverage cap, and everything that adds risk must
    //! keep both. The live-path acceptance test lives with the kit's live order path;
    //! this module pins the engine branch behaviour it relies on.
    use super::*;

    // Mirrors products/hl-agent: order cap 50, leverage 1x on 500 equity, loss cap 20.
    fn base_cfg() -> GuardrailConfig {
        GuardrailConfig {
            max_position_notional_usd: 1000.0,
            max_order_notional_usd: 50.0,
            max_leverage: 1.0,
            account_equity_usd: 500.0,
            daily_loss_cap_usd: 20.0,
            max_similar_actions: 3,
            loop_window_seconds: 60,
            max_calls_per_hour: 10,
        }
    }

    fn intent(is_buy: bool, size: f64, limit: Option<f64>) -> OrderIntent {
        OrderIntent { coin: "ETH".into(), is_buy, size, limit_price: limit, reduce_only: false, intent_id: None }
    }

    /// Saved ctx: long 2000 USD at a 2000 mark, built by hand (a rolled body is not Copy).
    fn ctx(long_usd: f64, mark: f64, now_ms: i64) -> Ctx {
        Ctx { now_ms, mark: Some(mark), position_notional: Some(long_usd.abs()), position_signed: Some(long_usd) }
    }

    fn blown(g: &mut Guardrail, now_ms: i64) {
        g.set_realized_pnl_today(-25.0, now_ms); // cap is -20: the day is over
    }

    #[test]
    fn close_is_not_blocked_by_the_order_cap_on_a_blown_day() {
        // The bug an outside user reported on sryantrabot/hl-agent#1: $2,000 long, sell
        // 0.2 ETH at 2000 = $400 notional against a $50 order cap.
        let mut g = Guardrail::new(base_cfg());
        let t = 1_730_000_000_000;
        blown(&mut g, t);
        let d = g.allow(&intent(false, 0.2, Some(2000.0)), ctx(2_000.0, 2000.0, t + 1));
        assert!(d.is_allow(), "a proven close must pass the order cap: {d:?}");
    }

    #[test]
    fn close_is_not_blocked_by_the_leverage_cap() {
        // Same close, but equity is 100 and the order is 400: the old code refused it on
        // max_leverage x equity even after the order cap was satisfied.
        let mut cfg = base_cfg();
        cfg.account_equity_usd = 100.0;
        let mut g = Guardrail::new(cfg);
        let t = 1_730_000_000_000;
        blown(&mut g, t);
        let d = g.allow(&intent(false, 0.2, Some(2000.0)), ctx(2_000.0, 2000.0, t + 1));
        assert!(d.is_allow(), "a proven close cannot raise leverage: {d:?}");
    }

    #[test]
    fn an_add_still_faces_both_caps() {
        // Buying more of an existing long is never a close: $200 > $50 order cap.
        let mut g = Guardrail::new(base_cfg());
        // Long only $500 so the position cap (1000) is not the thing refusing it.
        let d = g.allow(&intent(true, 0.1, Some(2000.0)), ctx(500.0, 2000.0, 1_000));
        assert!(!d.is_allow(), "an add must stay capped: {d:?}");
        assert!(d.rejected_reason().contains("order notional"), "{d:?}");
        assert!(!d.rejected_reason().contains("proved close"), "no close credit for an add: {d:?}");
    }

    #[test]
    fn an_unknown_position_is_still_capped() {
        let mut g = Guardrail::new(base_cfg());
        let d = g.allow(&intent(false, 0.2, Some(2000.0)), Ctx::simple(1_000, Some(2000.0)));
        assert!(!d.is_allow(), "silence is not consent: {d:?}");
        assert!(d.rejected_reason().contains("order notional"), "{d:?}");
    }

    #[test]
    fn a_reduce_only_flag_without_a_position_read_gets_no_credit() {
        // reduce_only is a client-supplied bool; it opens the daily-loss hatch (the venue
        // enforces it) but must NOT buy order budget without a position read.
        let mut g = Guardrail::new(base_cfg());
        let mut ro = intent(false, 0.2, Some(2000.0));
        ro.reduce_only = true;
        let d = g.allow(&ro, Ctx::simple(1_000, Some(2000.0)));
        assert!(!d.is_allow(), "reduce_only alone must not pass the order cap: {d:?}");
        assert!(d.rejected_reason().contains("order notional"), "{d:?}");
    }

    #[test]
    fn a_flip_gets_no_close_credit() {
        // Long +2000 and a sell of 1.01 ETH at 2000 = $2,020: one tick past the position,
        // so it opens a short. New risk keeps the ordinary cap.
        let mut g = Guardrail::new(base_cfg());
        let d = g.allow(&intent(false, 1.01, Some(2000.0)), ctx(2_000.0, 2000.0, 1_000));
        assert!(!d.is_allow(), "a flip is new risk: {d:?}");
        assert!(d.rejected_reason().contains("order notional"), "{d:?}");
        assert!(!d.rejected_reason().contains("proved close"), "{d:?}");
    }

    #[test]
    fn a_close_is_bracketed_by_the_slice_it_closes_never_the_whole_position() {
        // Critic 2026-11-14 item 1: short -12,000 at an 80k mark, $50 order cap. A buy
        // of 0.01 BTC at a wild limit 800k is priced at 8,000 by the order leg; the
        // closed slice is only 800, so 8,000 > 50 + 800 must be refused. The same order
        // at the mark (800 notional) is a real exit and must pass.
        let mut g = Guardrail::new(base_cfg());
        let c = ctx(-12_000.0, 80_000.0, 1_000);
        let d = g.allow(&intent(true, 0.01, Some(800_000.0)), c);
        assert!(!d.is_allow(), "a wild limit cannot spend the whole position: {d:?}");
        assert!(d.rejected_reason().contains("proved close"), "the reason names the credit: {d:?}");

        let mut g2 = Guardrail::new(base_cfg());
        let d = g2.allow(&intent(true, 0.01, None), c);
        assert!(d.is_allow(), "a market exit of 800 against a 12,000 short must pass: {d:?}");

        // Full close exactly at the position: 12,000 <= 50 + 12,000 -> allowed. The
        // order leg prices it at the mark (no limit), so 12,000 notional, and the
        // leverage cap (1 x 500) is skipped because a proven close cannot raise it.
        let mut g3 = Guardrail::new(base_cfg());
        let d = g3.allow(&intent(true, 0.15, None), ctx(-12_000.0, 80_000.0, 1_000));
        assert!(d.is_allow(), "0.15 BTC = 12,000 closes the short exactly: {d:?}");

        // ...and one tick past it is a flip that the caps refuse.
        let mut g4 = Guardrail::new(base_cfg());
        let d = g4.allow(&intent(true, 0.16, None), ctx(-12_000.0, 80_000.0, 1_000));
        assert!(!d.is_allow(), "0.16 BTC = 12,800 flips the short: {d:?}");
    }
}

//! Curve + pool math. Plain integers, no solana types.
//!
//! - curve: x = base_sol + sol_reserve, y = tokens_end + tokens_for_sale. mcap 30 SOL at the start, 420 SOL when
//!   sold out (0.3 / 4.2 on devnet). The buy that sells out bonds it: base_sol -> 0, y = pool_tokens, same price.
//! - pool: no sale can get the last x*y/supply lamports out (18.68 SOL at bonding). The boost spends 15 SOL of that
//!   on buy + burn, evenly over the first 5 min, and the platform takes the rest. No SOL has to come in, a boost
//!   raises base_sol and burns what it buys. base_sol never passes x*y/supply so the reserve covers every token
//!   outside the pool.
//! - fees: 0.8%, 1.5% w/ rewards, legacy coins 1%. Coins w/ rewards can open higher (`opening_fee`), the platform
//!   still gets just its 0.8%. Holder rewards: `Stream`, floor coins: `hand_in`.
//! - pair coins run the same math in their pair coin's units, on their own shape (`Reserves::starting`) and boost.
//! - rounding always favours the reserves, x*y never drops on the curve or in the pool.

pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
pub const DECIMALS: u8 = 6;
/// 1B tokens
pub const TOTAL_SUPPLY: u64 = 1_000_000_000_000_000;
/// `devnet` builds run the curve on 1/100 of the SOL, same token amounts (0.3 -> 4.2 SOL mcap)
pub const SOL_SCALE: u64 = if cfg!(feature = "devnet") { 100 } else { 1 };
/// starting virtual SOL, 420/13 SOL in lamports (divisible by 3 so the start price is exact).
/// devnet rounds it up and still opens at 0.3 SOL
pub const BASE_SOL: u64 = 32_307_692_307_u64.div_ceil(SOL_SCALE);
/// virtual tokens at the start, ~14/13 of supply. start price is 3e-5 lamports a base unit
pub const BASE_TOKENS: u64 = 1_076_923_076_900_000;
/// virtual tokens left once the curve sells out, ceil(BASE_TOKENS / sqrt(14)), since price = k/y^2 goes 14x
pub const TOKENS_END: u64 = 287_819_798_976_444;
/// what the curve sells (78.91% of supply), the rest sits in the vault for the pool
pub const CURVE_TOKENS: u64 = BASE_TOKENS - TOKENS_END;
pub const POOL_TOKENS: u64 = TOTAL_SUPPLY - CURVE_TOKENS;
/// platform fee, 0.8% in SOL on buys and sells (curve + pool). legacy coins stay on 1%
pub const FEE_BPS: u16 = 80;
/// +0.7% on coins with rewards (holders, the creator or the floor), 1.5% all in
pub const REWARDS_BPS: u16 = 70;
/// creator and floor coins can add 1-3% more on top, it goes where the 0.7% goes
pub const EXTRA_MAX_BPS: u16 = 300;
pub const BPS: u64 = 10_000;
/// a hand in gets 98% of its share of the floor, the 2% it leaves lifts the floor for the rest
pub const HAND_IN_BPS: u64 = 9_800;
/// Rewards run on clock hours, what comes in during one gets paid out over the next.
pub const WINDOW: i64 = 3600;
/// opening fee limits: 99% max, and at most a day to fall back to the coin's own fee
pub const OPENING_MAX_BPS: u16 = 9900;
pub const OPENING_MAX_SECONDS: u32 = 86_400;
/// SOL the boost spends on buy + burn, flat pace from bonding to BOOST_SECONDS later
pub const BOOST_SOL: u64 = 15 * LAMPORTS_PER_SOL / SOL_SCALE;
pub const BOOST_SECONDS: u64 = 300;
/// smallest boost before the end (5s worth of pace), so 60 boosts a coin at most
pub const BOOST_STEP: u64 = BOOST_SOL / 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathError {
    Zero,
    TooMany,
    Overflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserves {
    /// virtual SOL, the curve's until it bonds, after that what the boost has added
    pub base_sol: u64,
    pub tokens_end: u64,
    pub curve_tokens: u64,
    pub sol_reserve: u64,
    pub tokens_for_sale: u64,
    pub pool_tokens: u64,
    pub bonded: bool,
    pub fee_bps: u16,
}

impl Reserves {
    pub fn start() -> Reserves {
        Reserves::starting(BASE_SOL, TOKENS_END, CURVE_TOKENS)
    }
    /// a fresh curve of any shape, pair coins bring theirs
    pub fn starting(base: u64, tokens_end: u64, curve_tokens: u64) -> Reserves {
        Reserves {
            base_sol: base,
            tokens_end,
            curve_tokens,
            sol_reserve: 0,
            tokens_for_sale: curve_tokens,
            pool_tokens: 0,
            bonded: false,
            fee_bps: FEE_BPS,
        }
    }
    pub fn x(&self) -> u128 {
        self.base_sol as u128 + self.sol_reserve as u128
    }
    pub fn y(&self) -> u128 {
        if self.bonded {
            self.pool_tokens as u128
        } else {
            self.tokens_end as u128 + self.tokens_for_sale as u128
        }
    }
    /// mcap of `supply` tokens at the current price, in lamports
    pub fn market_cap(&self, supply: u64) -> u64 {
        (self.x() * supply as u128 / self.y()) as u64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buy {
    /// lamports paid incl. the fee. On the bonding buy this can be less than what was offered
    pub sol_in: u64,
    pub fee: u64,
    pub net: u64,
    pub tokens_out: u64,
    pub bonds: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sell {
    /// what leaves the reserve, fee included
    pub gross: u64,
    pub fee: u64,
    pub sol_out: u64,
    pub tokens_in: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boost {
    /// added to base_sol. virtual, no real SOL moves
    pub sol: u64,
    pub burned: u64,
    /// platform's cut out of the reserve, 0 except on the last boost
    pub rest: u64,
}

fn ceil_div(a: u128, b: u128) -> u128 {
    a.div_ceil(b)
}

fn fee_on(amount: u64, fee_bps: u16) -> u64 {
    ceil_div(amount as u128 * fee_bps as u128, BPS as u128) as u64
}

/// fee in bps `elapsed` secs after opening, from `start` down to `base` over `seconds`.
/// The part above `base` scales with (time left)^3, so ~70% of it is gone after the first third. Rounds up.
pub fn opening_fee(base: u16, start: u16, seconds: u32, elapsed: u64) -> u16 {
    let left = (seconds as u64).saturating_sub(elapsed) as u128;
    if left == 0 || start <= base {
        return base;
    }
    base + ceil_div((start - base) as u128 * left.pow(3), (seconds as u128).pow(3)) as u16
}

/// smallest gross that still leaves `net` after the fee
fn with_fee(net: u64, fee_bps: u16) -> Result<u64, MathError> {
    let gross = ceil_div(net as u128 * BPS as u128, (BPS - fee_bps as u64) as u128);
    u64::try_from(gross).map_err(|_| MathError::Overflow)
}

/// Spends up to `sol_in`. The buy that reaches the end of the curve gets only what's left and pays only for that.
pub fn buy(r: &Reserves, sol_in: u64) -> Result<Buy, MathError> {
    if r.bonded == false && r.tokens_for_sale == 0 {
        return Err(MathError::Overflow);
    }
    let fee = fee_on(sol_in, r.fee_bps);
    let net = sol_in.checked_sub(fee).ok_or(MathError::Overflow)?;
    if net == 0 {
        return Err(MathError::Zero);
    }
    let (x, y) = (r.x(), r.y());
    let k = x * y;
    let out = (y - ceil_div(k, x + net as u128)) as u64;
    if r.bonded || out < r.tokens_for_sale {
        if out == 0 {
            return Err(MathError::Zero);
        }
        return Ok(Buy { sol_in, fee, net, tokens_out: out, bonds: false });
    }
    let out = r.tokens_for_sale;
    let x_after = ceil_div(k, y - out as u128);
    let net = u64::try_from(x_after - x).map_err(|_| MathError::Overflow)?;
    let charged = with_fee(net, r.fee_bps)?;
    Ok(Buy { sol_in: charged, fee: charged - net, net, tokens_out: out, bonds: true })
}

/// on the curve you can only sell back what it sold, the pool takes any amount
pub fn sell(r: &Reserves, tokens_in: u64) -> Result<Sell, MathError> {
    if tokens_in == 0 {
        return Err(MathError::Zero);
    }
    if !r.bonded {
        let out = r.curve_tokens.checked_sub(r.tokens_for_sale).ok_or(MathError::Overflow)?;
        if tokens_in > out {
            return Err(MathError::TooMany);
        }
    }
    let (x, y) = (r.x(), r.y());
    let x_after = ceil_div(x * y, y + tokens_in as u128);
    let gross = (x - x_after) as u64;
    // base_sol is virtual, only the real reserve can pay out
    if gross > r.sol_reserve {
        return Err(MathError::Overflow);
    }
    let fee = fee_on(gross, r.fee_bps);
    let sol_out = gross - fee;
    if sol_out == 0 {
        return Err(MathError::Zero);
    }
    return Ok(Sell { gross, fee, sol_out, tokens_in });
}

/// Boost due `elapsed` secs after bonding, `supply` = current supply. It's what the pace has reached minus what's
/// allready spent. The last one also hands the platform the SOL no sale could ever take out.
pub fn boost(r: &Reserves, supply: u64, elapsed: u64) -> Result<Option<Boost>, MathError> {
    boost_of(r, supply, elapsed, BOOST_SOL)
}

/// `boost` for a coin that spends `total` on it, pair coins have their own
pub fn boost_of(r: &Reserves, supply: u64, elapsed: u64, total: u64) -> Result<Option<Boost>, MathError> {
    if !r.bonded || r.base_sol >= total {
        return Ok(None);
    }
    let last = elapsed >= BOOST_SECONDS;
    let reached = (total as u128 * elapsed.min(BOOST_SECONDS) as u128 / BOOST_SECONDS as u128) as u64;
    let sol = reached.saturating_sub(r.base_sol);
    if !last && sol < total / 60 {
        return Ok(None);
    }
    let (x, y) = (r.x() + sol as u128, r.y());
    let y_after = ceil_div(r.x() * y, x);
    let burned = (y - y_after) as u64;
    let left = supply.checked_sub(burned).filter(|s| *s > 0).ok_or(MathError::Overflow)?;
    // x with every token back in the pool, so `rest` is real SOL nobody can ever sell for
    let stuck = u64::try_from(x * y_after / left as u128).map_err(|_| MathError::Overflow)?;
    let rest = stuck.checked_sub(reached).ok_or(MathError::Overflow)?;
    Ok(Some(Boost { sol, burned, rest: if last { rest } else { 0 } }))
}

// TODO: fold these into the impl block up top
impl Reserves {
    pub fn apply_boost(&mut self, b: &Boost) -> Result<(), MathError> {
        self.pool_tokens = self.pool_tokens.checked_sub(b.burned).ok_or(MathError::Overflow)?;
        // rest moves from real to virtual SOL, so x and the price stay put
        self.sol_reserve = self.sol_reserve.checked_sub(b.rest).ok_or(MathError::Overflow)?;
        self.base_sol = self.base_sol.checked_add(b.sol).and_then(|v| v.checked_add(b.rest)).ok_or(MathError::Overflow)?;
        Ok(())
    }
    pub fn apply_buy(&mut self, b: &Buy) -> Result<(), MathError> {
        self.sol_reserve = self.sol_reserve.checked_add(b.net).ok_or(MathError::Overflow)?;
        if self.bonded {
            self.pool_tokens = self.pool_tokens.checked_sub(b.tokens_out).ok_or(MathError::Overflow)?;
            return Ok(());
        }
        self.tokens_for_sale = self.tokens_for_sale.checked_sub(b.tokens_out).ok_or(MathError::Overflow)?;
        if b.bonds {
            self.bonded = true;
            self.base_sol = 0;
            self.pool_tokens = TOTAL_SUPPLY.checked_sub(self.curve_tokens).ok_or(MathError::Overflow)?;
        }
        Ok(())
    }
    pub fn apply_sell(&mut self, s: &Sell) -> Result<(), MathError> {
        self.sol_reserve = self.sol_reserve.checked_sub(s.gross).ok_or(MathError::Overflow)?;
        if self.bonded {
            self.pool_tokens = self.pool_tokens.checked_add(s.tokens_in).ok_or(MathError::Overflow)?;
        } else {
            self.tokens_for_sale = self.tokens_for_sale.checked_add(s.tokens_in).ok_or(MathError::Overflow)?;
        }
        Ok(())
    }
}

/// What no sale can take out of a curve of this shape once it bonds: x*y/supply with every token back in its pool.
/// A boost has to stay under it. None if the shape doesn't work at all.
pub fn stuck(base: u64, tokens_end: u64, curve_tokens: u64) -> Option<u64> {
    if base == 0 || tokens_end == 0 || curve_tokens == 0 || curve_tokens >= TOTAL_SUPPLY {
        return None;
    }
    let k = (base as u128).checked_mul(tokens_end as u128 + curve_tokens as u128)?;
    let reserve = ceil_div(k, tokens_end as u128) - base as u128;
    u64::try_from(reserve * (TOTAL_SUPPLY - curve_tokens) as u128 / TOTAL_SUPPLY as u128).ok()
}

/// rewards' share of a `fee` charged at `fee_bps`: all of it but the platforms FEE_BPS of the trade, so an opening
/// fee's extra goes to the rewards too. Rounds down.
pub fn rewards_part(fee: u64, fee_bps: u16) -> u64 {
    if fee_bps == 0 {
        return 0;
    }
    (fee as u128 * fee_bps.saturating_sub(FEE_BPS) as u128 / fee_bps as u128) as u64
}

/// What a floor of `floor` lamports pays for `tokens` out of `supply`: 98% of their share. Rounds down so the
/// floor per token never drops, and the last tokens can't take it all.
pub fn hand_in(floor: u64, supply: u64, tokens: u64) -> Result<u64, MathError> {
    if tokens >= supply {
        return Err(MathError::TooMany);
    }
    let share = (floor as u128 * tokens as u128).checked_mul(HAND_IN_BPS as u128).ok_or(MathError::Overflow)?;
    let sol = share / (supply as u128 * BPS as u128);
    if sol == 0 {
        return Err(MathError::Zero);
    }
    Ok(sol as u64)
}

/// A loan on `tokens` out of `supply`: 98% of their share of what the pot is worth with its loans back in. Lending
/// keeps pot + lent the same, so every token can still borrow as much as before.
pub fn loan(pot: u64, lent: u64, supply: u64, tokens: u64) -> Result<u64, MathError> {
    hand_in(pot.checked_add(lent).ok_or(MathError::Overflow)?, supply, tokens)
}

pub fn window_end(now: i64) -> i64 {
    (now.div_euclid(WINDOW) + 1) * WINDOW
}

/// A coin's holder rewards. What trades bring in sits in `pot` untill the hour ends, then the next hour streams it
/// out evenly (`stream`, `streamed` so far) to the stakers, by their share of `staked`.
/// `acc` = paid per staked unit since the start, Q64.64 and wrapping (only diffs are used), see `earned`.
/// Nothing staked = that part of the stream goes back to the pot. An hour with no pot or no stakers pays nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stream {
    pub pot: u64,
    pub stream: u64,
    pub streamed: u64,
    pub window_end: i64,
    pub staked: u64,
    pub acc: u128,
}

impl Stream {
    pub fn new(now: i64) -> Stream {
        Stream { window_end: window_end(now), ..Stream::default() }
    }

    /// pays out what the pace has reached by `now`, each hour that ends starts streaming the pot
    pub fn advance(&mut self, now: i64) -> Result<(), MathError> {
        loop {
            let start = self.window_end - WINDOW;
            let t = now.min(self.window_end);
            if self.stream > 0 && t > start {
                let reached = (self.stream as u128 * (t - start) as u128 / WINDOW as u128) as u64;
                let fresh = reached.saturating_sub(self.streamed);
                self.streamed = self.streamed.max(reached);
                if self.staked > 0 {
                    self.acc = self.acc.wrapping_add(((fresh as u128) << 64) / self.staked as u128);
                } else {
                    self.pot = self.pot.checked_add(fresh).ok_or(MathError::Overflow)?;
                }
            }
            if now < self.window_end {
                return Ok(());
            }
            // no pot or nobody staked: skip to the hour `now` is in, the pot waits
            if self.staked == 0 || self.pot == 0 {
                (self.stream, self.streamed, self.window_end) = (0, 0, window_end(now));
                return Ok(());
            }
            (self.stream, self.pot, self.streamed) = (self.pot, 0, 0);
            self.window_end += WINDOW;
        }
    }
}

/// what `tokens` staked earned while `acc` went `from` -> `to`, rounded down.
/// split in hi/lo 64 bits so tokens * diff can't overflow u128
pub fn earned(from: u128, to: u128, tokens: u64) -> u64 {
    let per = to.wrapping_sub(from);
    let whole = (per >> 64).saturating_mul(tokens as u128);
    let part = ((per & u64::MAX as u128) * tokens as u128) >> 64;
    u64::try_from(whole.saturating_add(part)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// one SOL at this build's scale
    const SOL: u64 = LAMPORTS_PER_SOL / SOL_SCALE;
    /// sol_reserve once the curve is sold out
    const END_RESERVE: u64 = if SOL_SCALE == 1 { 88_576_623_264 } else { 885_766_236 };

    fn k(r: &Reserves) -> u128 {
        r.x() * r.y()
    }
    /// xorshift64*, good enough to vary amounts w/o pulling in a crate
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }
    fn bonded() -> Reserves {
        let mut r = Reserves::start();
        let all = buy(&r, 1_000 * SOL).unwrap();
        r.apply_buy(&all).unwrap();
        r
    }

    #[test]
    fn profile() {
        assert_eq!(BASE_TOKENS, 32_307_692_307 / 3 * 100_000);
        assert_eq!(32_307_692_307_u64 % 3, 0);
        assert_eq!(BASE_SOL, if SOL_SCALE == 1 { 32_307_692_307 } else { 323_076_924 });
        let start = Reserves::start();
        assert_eq!(start.market_cap(TOTAL_SUPPLY), 30 * SOL);
        // TOKENS_END = smallest y with y^2 >= BASE_TOKENS^2 / 14
        let b2 = BASE_TOKENS as u128 * BASE_TOKENS as u128 / 14;
        assert!((TOKENS_END as u128).pow(2) >= b2 && ((TOKENS_END - 1) as u128).pow(2) < b2);
        let end = Reserves { sol_reserve: (ceil_div(k(&start), TOKENS_END as u128) - BASE_SOL as u128) as u64, tokens_for_sale: 0, ..start };
        assert_eq!(end.sol_reserve, END_RESERVE);
        let mc = end.market_cap(TOTAL_SUPPLY);
        assert!(mc >= 420 * SOL && mc - 420 * SOL < 20, "{mc}");
        // real reserve over POOL_TOKENS gives the same ~420 SOL
        let pool_mc = end.sol_reserve as u128 * TOTAL_SUPPLY as u128 / POOL_TOKENS as u128;
        assert!((420 * SOL as u128).abs_diff(pool_mc) < 100, "{pool_mc}");
        // the ~18.68 SOL no sale can take out has to cover the boost
        let stuck = end.sol_reserve as u128 * POOL_TOKENS as u128 / TOTAL_SUPPLY as u128;
        assert!(stuck > 1_868 * SOL as u128 / 100 && stuck > BOOST_SOL as u128, "{stuck}");
        assert_eq!(CURVE_TOKENS + POOL_TOKENS, TOTAL_SUPPLY);
        assert_eq!(CURVE_TOKENS, 789_103_277_923_556);
    }

    #[test]
    fn first_buy_of_one_sol() {
        let r = Reserves::start();
        let b = buy(&r, SOL).unwrap();
        assert_eq!(b.fee, SOL * FEE_BPS as u64 / 10_000);
        assert_eq!(b.net, SOL - b.fee);
        assert!(!b.bonds);
        // ~32M tokens, 3.2% of supply
        assert!(b.tokens_out > 32_000_000_000_000 && b.tokens_out < 32_100_000_000_000, "{}", b.tokens_out);
    }

    #[test]
    fn buy_then_sell_never_gains() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for i in 0..2_000 {
            let mut r = if i % 2 == 0 { Reserves::start() } else { bonded() };
            let pre = buy(&r, 1_000 + rng.below(30 * SOL)).unwrap();
            r.apply_buy(&pre).unwrap();
            let Ok(b) = buy(&r, 1 + rng.below(20 * SOL)) else { continue };
            if b.bonds {
                continue;
            }
            r.apply_buy(&b).unwrap();
            let s = sell(&r, b.tokens_out).unwrap();
            assert!(s.sol_out < b.sol_in);
            assert!(s.gross <= b.net);
            r.apply_sell(&s).unwrap();
        }
    }

    #[test]
    fn k_never_drops_and_reserve_covers_every_holder() {
        let mut rng = Rng(42);
        let mut r = Reserves::start();
        let mut held: Vec<u64> = Vec::new();
        for _ in 0..20_000 {
            let before = k(&r);
            let was_bonded = r.bonded;
            if rng.below(3) > 0 || held.is_empty() {
                let Ok(b) = buy(&r, 1 + rng.below(3 * SOL)) else { continue };
                r.apply_buy(&b).unwrap();
                held.push(b.tokens_out);
            } else {
                let i = rng.below(held.len() as u64) as usize;
                let part = 1 + rng.below(held[i]);
                let Ok(s) = sell(&r, part) else { continue };
                r.apply_sell(&s).unwrap();
                // dbg!(part, s.sol_out);
                held[i] -= part;
                if held[i] == 0 {
                    held.swap_remove(i);
                }
            }
            // bonding swaps the virtual reserves for real ones so k changes there, within a phase it only grows
            if was_bonded == r.bonded {
                assert!(k(&r) >= before);
            }
            let outisde = if r.bonded { TOTAL_SUPPLY - r.pool_tokens } else { CURVE_TOKENS - r.tokens_for_sale };
            assert_eq!(held.iter().sum::<u64>(), outisde);
        }
        assert!(r.bonded, "the walk should reach the pool");
    }

    #[test]
    fn everyone_can_sell_back() {
        let mut rng = Rng(7);
        let mut r = Reserves::start();
        let mut held: Vec<u64> = Vec::new();
        for _ in 0..3_000 {
            if let Ok(b) = buy(&r, 1_000 + rng.below(SOL / 50)) {
                r.apply_buy(&b).unwrap();
                held.push(b.tokens_out);
            }
        }
        assert!(r.tokens_for_sale > 0 && r.sol_reserve > 20 * SOL);
        while let Some(h) = held.pop() {
            let s = sell(&r, h).unwrap();
            r.apply_sell(&s).unwrap();
        }
        assert_eq!(r.tokens_for_sale, CURVE_TOKENS);
        assert!(r.sol_reserve < 100_000, "{}", r.sol_reserve);
    }

    #[test]
    fn the_last_buy_takes_what_is_left_and_pays_only_for_it() {
        let mut r = Reserves::start();
        let b = buy(&r, 60 * SOL).unwrap();
        r.apply_buy(&b).unwrap();
        let last = buy(&r, 100 * SOL).unwrap();
        assert!(last.bonds);
        assert_eq!(last.tokens_out, r.tokens_for_sale);
        assert!(last.sol_in < 100 * SOL);
        assert_eq!(last.sol_in, last.net + last.fee);
        let curve_mc = {
            let mut c = r;
            c.sol_reserve += last.net;
            c.tokens_for_sale = 0;
            c.market_cap(TOTAL_SUPPLY)
        };
        assert!(curve_mc >= 420 * SOL && curve_mc < 420 * SOL + 1_000, "{curve_mc}");
        r.apply_buy(&last).unwrap();
        assert!(r.bonded);
        assert_eq!((r.tokens_for_sale, r.pool_tokens), (0, POOL_TOKENS));
        // END_RESERVE, give or take rounding from the two buys
        assert!(r.sol_reserve >= END_RESERVE && r.sol_reserve < END_RESERVE + 10, "{}", r.sol_reserve);
    }

    #[test]
    fn the_pool_continues_the_price() {
        let r = bonded();
        let mc = r.market_cap(TOTAL_SUPPLY);
        assert!((420 * SOL).abs_diff(mc) < 1_000, "{mc}");
        // pool buy pushes the price up, selling it back brings it down and never pays out more than it cost
        let b = buy(&r, 5 * SOL).unwrap();
        assert!(!b.bonds);
        let mut p = r;
        p.apply_buy(&b).unwrap();
        assert!(p.market_cap(TOTAL_SUPPLY) > mc);
        let s = sell(&p, b.tokens_out).unwrap();
        assert!(s.gross <= b.net && s.sol_out < b.sol_in);
        p.apply_sell(&s).unwrap();
        // the rounding lamport the pool keeps is worth ~5 lamports of mcap
        assert!(p.market_cap(TOTAL_SUPPLY) <= mc + 10, "{} {mc}", p.market_cap(TOTAL_SUPPLY));
        assert_eq!(p.pool_tokens, POOL_TOKENS);
    }

    #[test]
    fn the_pool_never_runs_dry() {
        let mut r = bonded();
        let k0 = k(&r);
        let mut left = CURVE_TOKENS;
        while left > 0 {
            let part = left.min(37_000_000_000_000);
            let s = sell(&r, part).unwrap();
            r.apply_sell(&s).unwrap();
            left -= part;
        }
        assert!(k(&r) >= k0);
        assert_eq!(r.pool_tokens, TOTAL_SUPPLY);
        // y is the whole supply, so x = k / supply, ~18.7 SOL stuck in the pool
        assert!(r.sol_reserve > 18 * SOL && r.sol_reserve < 19 * SOL, "{}", r.sol_reserve);
        // and a huge buy cant drain it
        let b = buy(&r, u64::MAX / 2).unwrap();
        assert!(b.tokens_out < r.pool_tokens);
    }

    #[test]
    fn exactly_the_end() {
        let r = Reserves::start();
        let all = buy(&r, 1_000 * SOL).unwrap();
        assert!(all.bonds);
        assert_eq!(all.tokens_out, CURVE_TOKENS);
        assert_eq!(all.net, END_RESERVE);
        let short = buy(&r, all.sol_in - 1).unwrap();
        assert!(!short.bonds && short.tokens_out < CURVE_TOKENS);
    }

    /// runs the boost due at `elapsed`, takes the burn off `supply` and checks k, x and the base_sol cap
    fn boosted(r: &mut Reserves, supply: &mut u64, elapsed: u64) -> Boost {
        let b = boost(r, *supply, elapsed).unwrap().unwrap();
        let (x, k0) = (r.x(), k(r));
        r.apply_boost(&b).unwrap();
        *supply -= b.burned;
        assert!(k(r) >= k0);
        assert_eq!(r.x(), x + b.sol as u128, "the platform's part moves no price");
        assert!(r.base_sol as u128 <= k(r) / *supply as u128);
        b
    }

    /// reserve left once every token outside the pool is sold back
    fn after_everyone_sells(mut r: Reserves, supply: u64) -> u64 {
        while r.pool_tokens < supply {
            let part = (supply - r.pool_tokens).min(37_000_000_000_000);
            let s = sell(&r, part).unwrap();
            r.apply_sell(&s).unwrap();
        }
        r.sol_reserve
    }

    #[test]
    fn the_boost_burns_15_sol_of_the_coin_over_five_minutes() {
        let mut r = bonded();
        let (mut supply, mc, reserve) = (TOTAL_SUPPLY, r.market_cap(TOTAL_SUPPLY), r.sol_reserve);
        assert_eq!(boost(&r, supply, 0), Ok(None));
        let (mut spent, mut burned) = (0, 0);
        for t in (11..BOOST_SECONDS).step_by(11) {
            let b = boosted(&mut r, &mut supply, t);
            assert_eq!(b.rest, 0);
            spent += b.sol;
            burned += b.burned;
            assert_eq!(spent, BOOST_SOL * t / BOOST_SECONDS);
            assert_eq!(boost(&r, supply, t), Ok(None), "nothing more is due yet");
        }
        assert_eq!(r.sol_reserve, reserve);
        let last = boosted(&mut r, &mut supply, BOOST_SECONDS + 3);
        assert_eq!(spent + last.sol, BOOST_SOL);
        burned += last.burned;
        assert_eq!(supply, TOTAL_SUPPLY - burned);
        // burns ~3.05% of supply, price +36.7%, mcap +32.5%, 4.27 SOL to the platform
        assert!(burned > 30_530_000_000_000 && burned < 30_550_000_000_000, "{burned}");
        let up = r.market_cap(TOTAL_SUPPLY) as u128 * 1_000 / mc as u128;
        assert!((1_366..=1_368).contains(&up), "{up}");
        let cap = r.market_cap(supply);
        assert!(cap > 556 * SOL && cap < 557 * SOL, "{cap}");
        assert!(last.rest > 426 * SOL / 100 && last.rest < 428 * SOL / 100, "{}", last.rest);
        assert_eq!(r.sol_reserve, reserve - last.rest);
        for t in [BOOST_SECONDS + 3, BOOST_SECONDS * 100] {
            assert_eq!(boost(&r, supply, t), Ok(None));
        }
        // reserve covers every holder, < 100 lamports left over
        assert!(after_everyone_sells(r, supply) < 100);
    }

    #[test]
    fn a_boost_nobody_sent_in_time_catches_up() {
        let (mut often, mut once) = (bonded(), bonded());
        let (mut a, mut b) = (TOTAL_SUPPLY, TOTAL_SUPPLY);
        for t in (7..BOOST_SECONDS).step_by(7) {
            boosted(&mut often, &mut a, t);
        }
        boosted(&mut often, &mut a, BOOST_SECONDS);
        let all = boosted(&mut once, &mut b, 86_400);
        assert_eq!(all.sol, BOOST_SOL);
        assert!(a.abs_diff(b) < 100 && often.sol_reserve.abs_diff(once.sol_reserve) < 100);
    }

    #[test]
    fn the_boost_waits_for_the_pool_and_its_pace() {
        assert_eq!(boost(&Reserves::start(), TOTAL_SUPPLY, BOOST_SECONDS), Ok(None));
        let mut r = bonded();
        let mut supply = TOTAL_SUPPLY;
        let step = BOOST_SECONDS / 60;
        assert_eq!(boost(&r, supply, step - 1), Ok(None));
        assert_eq!(boosted(&mut r, &mut supply, step).sol, BOOST_STEP);
        // a clock that steps back owes nothing
        assert_eq!(boost(&r, supply, step - 1), Ok(None));
        boosted(&mut r, &mut supply, BOOST_SECONDS - 1);
        // the last one pays whatever's left, however small
        assert_eq!(boosted(&mut r, &mut supply, BOOST_SECONDS).sol, BOOST_SOL / BOOST_SECONDS);
    }

    #[test]
    fn everyone_can_sell_at_any_point_of_the_boost() {
        let mut rng = Rng(0xB005_7000_0000_0001);
        for _ in 0..40 {
            let mut r = bonded();
            let mut supply = TOTAL_SUPPLY;
            let mut held = vec![CURVE_TOKENS];
            let (mut t, mut over) = (0, false);
            while !over {
                for _ in 0..rng.below(6) {
                    let k0 = k(&r);
                    if rng.below(2) == 0 {
                        let b = buy(&r, SOL / 100 + rng.below(20 * SOL)).unwrap();
                        r.apply_buy(&b).unwrap();
                        held.push(b.tokens_out);
                    } else if !held.is_empty() {
                        let i = rng.below(held.len() as u64) as usize;
                        let part = if rng.below(2) == 0 { held[i] } else { 1 + rng.below(held[i]) };
                        let Ok(s) = sell(&r, part) else { continue };
                        r.apply_sell(&s).unwrap();
                        held[i] -= part;
                        held.retain(|h| *h > 0);
                    }
                    assert!(k(&r) >= k0);
                }
                t += 6 + rng.below(20);
                over = boosted(&mut r, &mut supply, t).rest > 0;
                assert_eq!(over, t >= BOOST_SECONDS);
                assert_eq!(held.iter().sum::<u64>(), supply - r.pool_tokens);
                after_everyone_sells(r, supply);
            }
            assert!(after_everyone_sells(r, supply) < 1_000);
        }
    }

    #[test]
    fn a_boost_with_every_token_in_the_pool_leaves_it_trading() {
        let mut r = bonded();
        let mut supply = TOTAL_SUPPLY;
        let s = sell(&r, CURVE_TOKENS).unwrap();
        r.apply_sell(&s).unwrap();
        let b = boosted(&mut r, &mut supply, BOOST_SECONDS);
        // nobody holds any, so the platform gets all of it
        assert_eq!((r.pool_tokens, r.sol_reserve), (supply, 0));
        assert!(b.rest > 18 * SOL && b.rest < 19 * SOL, "{}", b.rest);
        let p = buy(&r, SOL).unwrap();
        r.apply_buy(&p).unwrap();
        let s = sell(&r, p.tokens_out).unwrap();
        assert!(s.sol_out < SOL);
        r.apply_sell(&s).unwrap();
        assert_eq!(r.pool_tokens, supply);
    }

    #[test]
    fn filling_a_curve_for_its_boost_costs_more_than_it_gives() {
        let all = buy(&Reserves::start(), 1_000 * SOL).unwrap();
        let mut r = bonded();
        let mut supply = TOTAL_SUPPLY;
        boosted(&mut r, &mut supply, BOOST_SECONDS);
        let back = sell(&r, all.tokens_out).unwrap();
        // ~5.7 SOL lost at 0.8% with nobody else trading
        let lost = all.sol_in - back.sol_out;
        assert!(lost > 56 * SOL / 10 && lost < 57 * SOL / 10, "{lost}");
    }

    #[test]
    fn an_opening_fee_falls_to_the_coins_own() {
        let at = |t| opening_fee(100, 5_000, 600, t);
        assert_eq!([0, 60, 120, 300, 480, 599, 600, 601, u64::MAX].map(at), [5_000, 3_673, 2_609, 713, 140, 101, 100, 100, 100]);
        // no opening at all, and one set below the coin's fee
        assert_eq!((opening_fee(FEE_BPS, 0, 0, 0), opening_fee(FEE_BPS, 50, 600, 0)), (FEE_BPS, FEE_BPS));
        let mut rng = Rng(0x0FEE_0000_0000_0001);
        for _ in 0..300 {
            let start = FEE_BPS + 1 + rng.below((OPENING_MAX_BPS - FEE_BPS) as u64) as u16;
            let seconds = 1 + rng.below(OPENING_MAX_SECONDS as u64) as u32;
            assert_eq!(opening_fee(FEE_BPS, start, seconds, 0), start);
            assert_eq!(opening_fee(FEE_BPS, start, seconds, seconds as u64), FEE_BPS);
            let mut last = start;
            for i in 0..=200 {
                let fee = opening_fee(FEE_BPS, start, seconds, seconds as u64 * i / 200);
                assert!(fee <= last && fee >= FEE_BPS);
                last = fee;
            }
        }
    }

    #[test]
    fn a_high_fee_leaves_the_reserves_whole() {
        let mut rng = Rng(0x0FEE_0000_0000_0002);
        for i in 0..4_000 {
            let mut r = if i % 2 == 0 { Reserves::start() } else { bonded() };
            r.fee_bps = FEE_BPS + rng.below((OPENING_MAX_BPS - FEE_BPS) as u64 + 1) as u16;
            let paid = 1_000 + rng.below(200 * SOL);
            let b = buy(&r, paid).unwrap();
            assert!(b.sol_in <= paid && b.sol_in == b.net + b.fee);
            assert!(b.fee >= fee_on(b.sol_in, r.fee_bps));
            // fee is purely on top, the same net with no fee buys exactly the same tokens
            assert_eq!(buy(&Reserves { fee_bps: 0, ..r }, b.net).unwrap().tokens_out, b.tokens_out);
            let k0 = k(&r);
            r.apply_buy(&b).unwrap();
            assert!(b.bonds || k(&r) >= k0);
            assert!(sell(&Reserves { fee_bps: FEE_BPS, ..r }, b.tokens_out).map_or(0, |s| s.sol_out) < b.sol_in);
        }
        // max opening fee still bonds the curve and only charges what it needs, 100x END_RESERVE at 99%
        let r = Reserves { fee_bps: OPENING_MAX_BPS, ..Reserves::start() };
        let all = buy(&r, 10_000 * SOL).unwrap();
        assert!(all.bonds && all.net == END_RESERVE && all.sol_in == 100 * END_RESERVE, "{all:?}");
    }

    #[test]
    fn dust_and_limits() {
        let r = Reserves::start();
        assert_eq!(buy(&r, 0), Err(MathError::Zero));
        assert_eq!(buy(&r, 1), Err(MathError::Zero));
        assert_eq!(sell(&r, 0), Err(MathError::Zero));
        assert_eq!(sell(&r, 1), Err(MathError::TooMany));
        let mut r2 = r;
        let b = buy(&r2, SOL).unwrap();
        r2.apply_buy(&b).unwrap();
        assert_eq!(sell(&r2, b.tokens_out + 1), Err(MathError::TooMany));
        assert_eq!(sell(&r2, 1), Err(MathError::Zero));
        assert!(buy(&r2, u64::MAX).unwrap().bonds);
        let p = bonded();
        assert_eq!(sell(&p, 1), Err(MathError::Zero));
        assert_eq!(buy(&p, 1), Err(MathError::Zero));
    }

    /// a timestamp on the hour for the stream tests
    const HOUR: i64 = 1_800_000_000 - 1_800_000_000 % WINDOW;

    #[test]
    fn a_trade_on_a_coin_with_rewards_leaves_the_platform_its_0_8_percent_whatever_its_fee() {
        for (fee_bps, sol) in [(FEE_BPS + REWARDS_BPS, SOL), (FEE_BPS + REWARDS_BPS, 7_777), (FEE_BPS + REWARDS_BPS + EXTRA_MAX_BPS, 99_999), (9_900, SOL), (2_500, 123_456_789)] {
            let fee = fee_on(sol, fee_bps);
            let part = rewards_part(fee, fee_bps);
            assert!(part <= fee && (fee - part).abs_diff(sol * FEE_BPS as u64 / 10_000) <= 1, "{fee_bps} {sol}: {part}");
        }
        // at the coins own 1.5% thats the same 0.7% as before
        assert_eq!(rewards_part(1_500, 150), 700);
        assert_eq!(rewards_part(5_000, 5_000), 4_920);
    }

    #[test]
    fn an_hours_rewards_pay_out_over_the_next_hour_by_stake() {
        let mut s = Stream::new(HOUR);
        assert_eq!(s.window_end, HOUR + WINDOW);
        let (a, b) = (1_000_000, 3_000_000);
        s.staked = a + b;
        let at = s.acc;
        s.advance(HOUR + WINDOW / 6).unwrap();
        s.pot += SOL;
        s.advance(HOUR + WINDOW - 1).unwrap();
        assert_eq!((earned(at, s.acc, a), s.pot), (0, SOL));
        // next hour streams it out evenly, 1/4 and 3/4 by stake
        s.advance(HOUR + WINDOW + WINDOW / 2).unwrap();
        assert_eq!((s.pot, s.stream), (0, SOL));
        assert!(earned(at, s.acc, a).abs_diff(SOL / 8) <= 1);
        s.advance(HOUR + 2 * WINDOW).unwrap();
        let (ea, eb) = (earned(at, s.acc, a), earned(at, s.acc, b));
        assert!(ea.abs_diff(SOL / 4) <= 1 && eb.abs_diff(3 * SOL / 4) <= 1, "{ea} {eb}");
        assert!(ea + eb <= SOL && SOL - ea - eb <= 2);
        s.advance(HOUR + 9 * WINDOW).unwrap();
        assert_eq!((earned(at, s.acc, a), s.stream, s.window_end), (ea, 0, HOUR + 10 * WINDOW));
    }

    #[test]
    fn an_hour_with_nothing_staked_keeps_its_rewards_for_the_next_stakes() {
        let mut s = Stream::new(HOUR);
        s.pot += SOL;
        s.advance(HOUR + 3 * WINDOW + 10).unwrap();
        assert_eq!((s.pot, s.stream, s.window_end), (SOL, 0, HOUR + 4 * WINDOW));
        // a stake made mid-hour starts the payout at the next hour
        s.staked = 5;
        let at = s.acc;
        s.advance(HOUR + 4 * WINDOW).unwrap();
        assert_eq!((s.pot, s.stream), (0, SOL));
        // everyone unstaking halfway sends the other half back to the pot
        s.advance(HOUR + 4 * WINDOW + WINDOW / 2).unwrap();
        let half = earned(at, s.acc, 5);
        assert!(half.abs_diff(SOL / 2) <= 1);
        s.staked = 0;
        s.advance(HOUR + 5 * WINDOW).unwrap();
        assert_eq!(s.pot, SOL - SOL / 2);
        assert_eq!(earned(at, s.acc, 5), half);
    }

    #[test]
    fn a_stake_earns_only_for_the_time_it_is_in() {
        let mut s = Stream::new(HOUR);
        s.staked = 100;
        s.pot = 36 * SOL;
        s.advance(HOUR + WINDOW).unwrap();
        // 2nd stake of the same size a minute before the end gets half of that minute
        s.advance(HOUR + 2 * WINDOW - 60).unwrap();
        let (first, late) = (s.acc, s.acc);
        s.staked = 200;
        s.advance(HOUR + 2 * WINDOW).unwrap();
        let minute = 36 * SOL * 60 / WINDOW as u64;
        assert!(earned(late, s.acc, 100).abs_diff(minute / 2) <= 1);
        assert!(earned(0, first, 100).abs_diff(36 * SOL - minute) <= 1);
    }

    #[test]
    fn a_stream_read_once_or_every_minute_pays_the_same_and_never_more_than_came_in() {
        let mut rng = Rng(0x5EED_0000_0000_0002);
        for _ in 0..200 {
            let staked = 1 + rng.below(TOTAL_SUPPLY);
            let (mut once, mut often) = (Stream { staked, ..Stream::new(HOUR) }, Stream { staked, ..Stream::new(HOUR) });
            let mut came = 0;
            let hours = 1 + rng.below(6) as i64;
            for h in 0..hours {
                let fee = rng.below(50 * SOL);
                came += fee;
                for s in [&mut once, &mut often] {
                    s.advance(HOUR + h * WINDOW + 1).unwrap();
                    s.pot += fee;
                }
                for m in 1..WINDOW / 60 {
                    often.advance(HOUR + h * WINDOW + m * 60).unwrap();
                }
            }
            let end = HOUR + (hours + 2) * WINDOW;
            once.advance(end).unwrap();
            often.advance(end).unwrap();
            let (a, b) = (earned(0, once.acc, staked), earned(0, often.acc, staked));
            assert!(a <= came && b <= came, "{a} {b} {came}");
            assert!(came - a <= 4 * hours as u64 + 4 && came - b <= 400 * hours as u64, "{a} {b} {came}");
        }
    }

    /// floor per token went from (floor, supply) to (floor2, supply2) without dropping
    fn no_lower(floor: u64, supply: u64, floor2: u64, supply2: u64) -> bool {
        floor2 as u128 * supply as u128 >= floor as u128 * supply2 as u128
    }

    #[test]
    fn a_hand_in_gets_98_percent_of_its_share() {
        // a tenth of the supply on a 1 SOL floor
        assert_eq!(hand_in(SOL, TOTAL_SUPPLY, TOTAL_SUPPLY / 10), Ok(SOL / 10 * 98 / 100));
        assert_eq!(hand_in(1_000_000, 1_000, 1), Ok(980));
        assert_eq!(hand_in(1_000_000, 1_000, 999), Ok(979_020));
        assert_eq!(hand_in(SOL, TOTAL_SUPPLY, 0), Err(MathError::Zero));
        // dust rounds to nothing, a hand in of every token there is can't happen
        assert_eq!(hand_in(SOL, TOTAL_SUPPLY, 1), Err(MathError::Zero));
        assert_eq!(hand_in(SOL, 1_000, 1_000), Err(MathError::TooMany));
        assert_eq!(hand_in(SOL, 0, 0), Err(MathError::TooMany));
        assert_eq!(hand_in(0, TOTAL_SUPPLY, TOTAL_SUPPLY / 2), Err(MathError::Zero));
        assert!(hand_in(u64::MAX, TOTAL_SUPPLY, TOTAL_SUPPLY - 1).unwrap() < u64::MAX);
    }

    #[test]
    fn the_floor_never_drops_and_always_pays_every_holder() {
        let mut rng = Rng(0xF100_0000_0000_0001);
        for _ in 0..300 {
            // tokens people hold, the rest of the supply sits in the curve/pool and never hands in
            let mut held: Vec<u64> = (0..1 + rng.below(20)).map(|_| 1 + rng.below(TOTAL_SUPPLY / 40)).collect();
            let (mut floor, mut supply) = (rng.below(500 * SOL), TOTAL_SUPPLY);
            let mut paid = 0u64;
            let start = floor;
            let mut came = 0;
            while !held.is_empty() {
                // trades feed the floor in between
                if rng.below(3) == 0 {
                    let fee = rng.below(SOL);
                    floor += fee;
                    came += fee;
                }
                let i = rng.below(held.len() as u64) as usize;
                let part = if rng.below(2) == 0 { held[i] } else { 1 + rng.below(held[i]) };
                let Ok(sol) = hand_in(floor, supply, part) else {
                    // refused as dust, they keep it and stop trying
                    held[i] -= part;
                    held.retain(|h| *h > 0);
                    continue;
                };
                assert!(no_lower(floor, supply, floor - sol, supply - part), "{floor} {supply} {sol} {part}");
                floor -= sol;
                supply -= part;
                paid += sol;
                held[i] -= part;
                held.retain(|h| *h > 0);
            }
            // everyone's out, nothing was paid that didn't come in, and whats left is still worth as much a token
            assert_eq!(start + came, floor + paid);
            assert!(supply >= TOTAL_SUPPLY / 2);
            assert!(no_lower(start, TOTAL_SUPPLY, floor, supply));
        }
    }

    #[test]
    fn a_loan_counts_whats_lent_out() {
        assert_eq!(loan(SOL, 0, TOTAL_SUPPLY, TOTAL_SUPPLY / 10), Ok(SOL / 10 * 98 / 100));
        // half the pot lent out, a token borrows the same
        assert_eq!(loan(SOL / 2, SOL / 2, TOTAL_SUPPLY, TOTAL_SUPPLY / 10), loan(SOL, 0, TOTAL_SUPPLY, TOTAL_SUPPLY / 10));
        assert_eq!(loan(0, 1_000_000, 1_000, 1), Ok(980));
        assert_eq!(loan(0, 0, TOTAL_SUPPLY, TOTAL_SUPPLY / 2), Err(MathError::Zero));
        assert_eq!(loan(SOL, SOL, 1_000, 1_000), Err(MathError::TooMany));
        assert_eq!(loan(u64::MAX, 1, TOTAL_SUPPLY, 1), Err(MathError::Overflow));
    }

    #[test]
    fn the_pot_always_covers_every_loan_and_never_loses() {
        let mut rng = Rng(0x10A2_0000_0000_0001);
        for _ in 0..300 {
            // tokens people hold, each can lock some or pay back a loan
            let mut free: Vec<u64> = (0..1 + rng.below(20)).map(|_| 1 + rng.below(TOTAL_SUPPLY / 40)).collect();
            let mut loans: Vec<(u64, u64)> = vec![];
            let (mut pot, mut lent) = (rng.below(500 * SOL), 0u64);
            let start = pot;
            let mut came = 0;
            for _ in 0..200 {
                if rng.below(3) == 0 {
                    let fee = rng.below(SOL);
                    pot += fee;
                    came += fee;
                }
                if !loans.is_empty() && rng.below(3) == 0 {
                    let (tokens, owed) = loans.swap_remove(rng.below(loans.len() as u64) as usize);
                    pot += owed;
                    lent -= owed;
                    free.push(tokens);
                    continue;
                }
                free.retain(|f| *f > 0);
                if free.is_empty() {
                    continue;
                }
                let i = rng.below(free.len() as u64) as usize;
                let part = if rng.below(2) == 0 { free[i] } else { 1 + rng.below(free[i]) };
                let Ok(sol) = loan(pot, lent, TOTAL_SUPPLY, part) else {
                    continue;
                };
                assert!(sol <= pot, "{pot} {lent} {sol} {part}");
                pot -= sol;
                lent += sol;
                free[i] -= part;
                loans.push((part, sol));
            }
            assert_eq!(start + came, pot + lent);
            assert_eq!(lent, loans.iter().map(|l| l.1).sum::<u64>());
            // everyone still free could borrow on all of it at once
            let rest: u64 = free.iter().sum();
            if rest > 0 {
                assert!(loan(pot, lent, TOTAL_SUPPLY, rest).map_or(true, |sol| sol <= pot));
            }
        }
    }

    #[test]
    fn what_a_stake_earned_is_exact_for_any_size() {
        let per = (3u128 << 64) + (1u128 << 63);
        assert_eq!(earned(5, 5 + per, 10), 35);
        assert_eq!(earned(u128::MAX - 1, per - 2, 2), 7);
        assert_eq!(earned(0, 1 << 64, TOTAL_SUPPLY), TOTAL_SUPPLY);
    }
}

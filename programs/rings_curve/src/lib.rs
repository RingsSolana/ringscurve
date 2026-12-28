//! rings_curve: one constant-product bonding curve per mint, 30 -> 420 SOL mcap (devnet builds: /100), then a pool
//! on its real reserves. Every trade runs inside our own ring of Helius's shielded pool.
//!
//! - `create` mints all 1B tokens (6 dec) to the curve, immutable metadata, mint authority dropped. Paid with the
//!   creator's SOL from the ring so no wallet of theirs shows up. `create_and_buy` adds the creator's first buy.
//! - fees in SOL: 0.8% platform (legacy coins 1%), +0.7% on coins with rewards or a floor. Those can also open at a
//!   higher fee, the extra goes where the 0.7% goes. The platform never takes more than its 0.8%.
//! - the buy that takes the last curve token bonds it (88.58 SOL vs 210.9M tokens). The 18.68 SOL no sale can take
//!   out is the boost: 15 SOL buys and burns over the first 5 min, the rest goes to the platform.
//! - floor coins (rising floor vow) keep their 0.7% as a floor under every token. `hand_in` pays 98% of a share of
//!   it and burns the tokens, so the floor per token only goes up.
//! - loans coins (loans vow) keep it as a pot holders borrow from. `borrow` lends 98% of a share of it against
//!   tokens locked in the curve, no deadline and no interest, `repay` brings the same back and unlocks them.
//! - relayer only (ours or one `set_relayers` lists): create, create_and_buy, buy, sell, hand_in, stake, and
//!   borrow/repay with the loan key signing. ours alone: payout, refill. anyone: exit, boost, and
//!   unstake/claim_creator with the stake/creator key signing. upgrade authority: set_relayer, set_relayers,
//!   init_ring, claim_fees, and close_curve on devnet builds.
//! - tokens only leave the ring into the curve (sell, hand_in, stake, borrow) and no note gets made outside it.
//!   Proofs or stake/creator/loan keys fix where things pay out, the relayer cant redirect them. Public: reserves,
//!   metadata and trade sizes.
//! - pair coins (USDC) run their curve in the pair coin, shape from its `PairConfig`. Trades still pay and get paid
//!   in SOL, swapped through the one program the config names, and the payment signs the worst rate it takes.
//!   Rewards, the floor and platform fees stay in the pair coin. The `*_pair` ixs are theirs, the SOL ones refuse them.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    instruction::{get_stack_height, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT},
    program::{invoke, invoke_signed},
};
use anchor_lang::system_program;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::{instruction::AuthorityType, native_mint};
use anchor_spl::token::{self, Mint, MintTo, SetAuthority, Token, TokenAccount};
use solana_sha256_hasher::hash;
use std::io::{ErrorKind, Read, Result as IoResult, Write};

pub mod math;

use math::MathError;

declare_id!("BGKujTTHo42nrHgaU6hJ9X8Wuzy2rMNwaiQssfvqring");

pub const CURVE_SEED: &[u8] = b"curve";
pub const SOL_SEED: &[u8] = b"sol";
pub const EXIT_SEED: &[u8] = b"exit";
pub const CONFIG_SEED: &[u8] = b"config";
pub const METADATA_SEED: &[u8] = b"metadata";
pub const STAKE_SEED: &[u8] = b"stake";
pub const LOAN_SEED: &[u8] = b"loan";
pub const PAIR_SEED: &[u8] = b"pair";
/// signs pair swaps and owns nothing but the route's token accounts
pub const ROUTE_SEED: &[u8] = b"route";
/// the route's wSOL account, only open inside a pair trade
pub const WSOL_SEED: &[u8] = b"wsol";

/// metaplex limits, bytes
pub const NAME_MAX: usize = 32;
pub const SYMBOL_MAX: usize = 10;
pub const URI_MAX: usize = 200;
/// Relay fee cap on trades, hand ins, exits, stakes and creator claims. A sig + one nullifier costs 10k lamports
/// on devnet.
pub const MAX_RELAY_FEE: u64 = 1_000_000;
/// how many relayers `set_relayers` can list next to ours
pub const MAX_RELAYERS: usize = 16;
/// Metaplex metadata, and token-2022 whose token accounts `ring_call` checks too.
pub const METADATA_PROGRAM: Pubkey = pubkey!("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");
pub const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
/// Helius shielded pool and the ix tags we call on it.
pub const POOL_PROGRAM: Pubkey = pubkey!("ring1GaLCuJnkUMVkX2JeZLTTX17wKsV4fZmPVzXANW");
pub const CREATE_SPL_INTERFACE: u8 = 7;
pub const CREATE_RING_CONFIG: u8 = 8;
pub const RING_DEPOSIT: u8 = 18;
pub const RING_TRANSACT: u8 = 19;
/// Our ring's config is this program's `ring_auth` pda, so only we can sign as it.
pub const RING_AUTH_SEED: &[u8] = b"ring_auth";
pub const RING_CONFIG: Pubkey = pubkey!("2KXWKvDunyWRzFhDAVr9q7KVLJBGzary1sr7HoaYb6zm");
pub const RING_AUTH_BUMP: u8 = 255;

/// Domain tags for the terms a payment signs (`check_terms`).
pub const BUY_TERMS: &[u8] = b"rings-curve/buy";
pub const SELL_TERMS: &[u8] = b"rings-curve/sell";
pub const CREATE_BUY_TERMS: &[u8] = b"rings-curve/create-buy";
pub const CREATE_TERMS: &[u8] = b"rings-curve/create";
pub const STAKE_TERMS: &[u8] = b"rings-curve/stake";
pub const HAND_IN_TERMS: &[u8] = b"rings-curve/hand-in";
pub const BORROW_TERMS: &[u8] = b"rings-curve/borrow";
pub const REPAY_TERMS: &[u8] = b"rings-curve/repay";
pub const BUY_PAIR_TERMS: &[u8] = b"rings-curve/buy-pair";
pub const SELL_PAIR_TERMS: &[u8] = b"rings-curve/sell-pair";
pub const CREATE_PAIR_TERMS: &[u8] = b"rings-curve/create-pair";
pub const CREATE_BUY_PAIR_TERMS: &[u8] = b"rings-curve/create-buy-pair";
/// swap rates are what comes out per RATE_ONE going in
pub const RATE_ONE: u64 = 1_000_000_000;
/// Domain tag for the payout record chain (`link`).
pub const PAYOUT_LINK: &[u8] = b"rings-curve/payout";

/// `Payee` kinds: no rewards, stakers, the creator's key, the coin's own floor (see `hand_in`) or a pot its holders
/// borrow from (see `borrow`).
pub const NO_REWARDS: u8 = 0;
pub const HOLDERS: u8 = 1;
pub const CREATOR: u8 = 2;
pub const FLOOR: u8 = 3;
pub const LOANS: u8 = 4;
/// 1 token
pub const MIN_STAKE: u64 = 1_000_000;
/// Relay fee cap on payout, refill and unstake.
pub const MAX_PAYOUT_FEE: u64 = 20_000;
/// Least a stake must be owed before a payout goes out.
pub const PAYOUT_MIN: u64 = 100_000;
/// Float a stake tries to keep above rent for refill fees, payouts top it up. Holder's SOL, back on unstake.
pub const REFILL_SOL: u64 = 100_000;

/// Recipient of a ring deposit, built by the members wallet. `owner_utxo_hash` = Poseidon(owner hash, blinding) so
/// nothing in here names the owner. The pool publishes it as is.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, PartialEq, Eq, Debug)]
pub struct RingRecipient {
    pub view_tag: [u8; 32],
    pub owner_utxo_hash: [u8; 32],
    pub ring_data_hash: [u8; 32],
    pub tx_viewing_pk: [u8; 33],
    pub salt: [u8; 16],
    pub ciphertext: Vec<u8>,
}

/// Opening fee: `fee_bps` decaying to the base fee over `seconds` (`math::opening_fee`), both sides, gone once bonded
/// (the bonding buy still pays it). All zeros = none, encoded as 0 bytes so old accounts and calls still decode.
/// New ones need a payee, the extra is theirs. Old coins w/o one keep sending it to the platform.
#[derive(InitSpace, Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Opening {
    pub fee_bps: u16,
    pub seconds: u32,
}

impl Opening {
    fn allowed(&self, base: u16) -> bool {
        *self == Opening::default()
            || (self.fee_bps > base && self.fee_bps <= math::OPENING_MAX_BPS && (1..=math::OPENING_MAX_SECONDS).contains(&self.seconds))
    }

    fn write_full<W: Write>(&self, w: &mut W) -> IoResult<()> {
        w.write_all(&self.fee_bps.to_le_bytes())?;
        w.write_all(&self.seconds.to_le_bytes())
    }
}

impl AnchorSerialize for Opening {
    fn serialize<W: Write>(&self, w: &mut W) -> IoResult<()> {
        if *self == Opening::default() {
            return Ok(());
        }
        self.write_full(w)
    }
}

impl AnchorDeserialize for Opening {
    fn deserialize_reader<R: Read>(r: &mut R) -> IoResult<Opening> {
        // NOTE: plain read() on purpose, 0 bytes back = no opening (legacy data), 1-5 is junk
        let mut b = [0u8; 6];
        match r.read(&mut b)? {
            0 => Ok(Opening::default()),
            6 => Ok(Opening { fee_bps: u16::from_le_bytes([b[0], b[1]]), seconds: u32::from_le_bytes([b[2], b[3], b[4], b[5]]) }),
            _ => Err(ErrorKind::InvalidData.into()),
        }
    }
}

/// Where the 0.7% rewards (plus an extra fee, and an opening fee's extra) go. `key` is only used for CREATOR, it
/// signs the claims. FLOOR and LOANS keep them in the coin.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Payee {
    pub kind: u8,
    pub key: Pubkey,
}

/// Optional create args. Only encoded when set (opening in full if a payee follows) so older clients' calls decode:
/// nothing, the opening (fee_bps u16 + seconds u32, LE), or the opening + the payee kind byte (+ the key for CREATOR).
/// Hand-written codec, the IDL marks it and `Tail` custom (src/idl.rs), clients write these bytes themselves.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Launch {
    pub opening: Opening,
    pub payee: Payee,
    /// on top of the 1.5%, all of it goes w/ the 0.7%. creator, floor and loans coins only
    pub extra_bps: u16,
}

impl From<Opening> for Launch {
    fn from(opening: Opening) -> Launch {
        Launch { opening, ..Launch::default() }
    }
}

impl Launch {
    fn fee_bps(&self) -> u16 {
        if self.payee.kind == NO_REWARDS {
            math::FEE_BPS
        } else {
            math::FEE_BPS + math::REWARDS_BPS + self.extra_bps
        }
    }

    /// whole percents upto EXTRA_MAX_BPS, to a creator key, a floor or a loans pot. holder coins never get one
    fn extra_ok(&self) -> bool {
        self.extra_bps == 0 || (self.extra_bps % 100 == 0 && self.extra_bps <= math::EXTRA_MAX_BPS && matches!(self.payee.kind, CREATOR | FLOOR | LOANS))
    }

    /// Creator key, if any. The create payment has to sign it.
    fn creator(&self) -> Option<Pubkey> {
        if self.payee.kind == CREATOR {
            return Some(self.payee.key);
        }
        None
    }
}

impl AnchorSerialize for Launch {
    fn serialize<W: Write>(&self, w: &mut W) -> IoResult<()> {
        if self.payee.kind == NO_REWARDS {
            return self.opening.serialize(w);
        }
        self.opening.write_full(w)?;
        w.write_all(&[self.payee.kind])?;
        if self.payee.kind == CREATOR {
            self.payee.key.serialize(w)?;
        }
        if self.extra_bps != 0 {
            w.write_all(&self.extra_bps.to_le_bytes())?;
        }
        Ok(())
    }
}

impl AnchorDeserialize for Launch {
    fn deserialize_reader<R: Read>(r: &mut R) -> IoResult<Launch> {
        let opening = Opening::deserialize_reader(r)?;
        let mut kind = [0u8; 1];
        if r.read(&mut kind)? == 0 {
            return Ok(Launch { opening, ..Launch::default() });
        }
        let key = match kind[0] {
            HOLDERS | FLOOR | LOANS => Pubkey::default(),
            CREATOR => Pubkey::deserialize_reader(r)?,
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        // extra fee last, 2 bytes or nothing
        let mut extra = [0u8; 2];
        let extra_bps = match r.read(&mut extra)? {
            0 => 0,
            2 => u16::from_le_bytes(extra),
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        Ok(Launch { opening, payee: Payee { kind: kind[0], key }, extra_bps })
    }
}

/// Per coin rewards. `held` = reward lamports still in the SOL vault, counted seperate from `fees_owed`. Creator coins
/// can claim all of it. Holder coins: an hour's take waits in `pot`, then streams out over the next hour to the
/// `staked` tokens pro rata, `acc` = paid per token unit so far, x 2^64 (`math::Stream`). Floor coins: `held` is
/// the floor itself, hand ins take out what they get (`paid`, `claims` counts them). Loans coins: `held` is the pot,
/// `paid` whats lent out and not back yet, `staked` the tokens locked under loans, `stakes` the open loans and
/// `claims` every loan made.
#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rewards {
    pub kind: u8,
    pub key: Pubkey,
    pub held: u64,
    pub paid: u64,
    pub stakes: u32,
    pub claims: u32,
    pub pot: u64,
    pub stream: u64,
    pub streamed: u64,
    pub window_end: i64,
    pub staked: u64,
    pub acc: u128,
}

impl Rewards {
    fn new(payee: Payee, now: i64) -> Rewards {
        match payee.kind {
            HOLDERS => Rewards { kind: HOLDERS, window_end: math::window_end(now), ..Rewards::default() },
            CREATOR => Rewards { kind: CREATOR, key: payee.key, ..Rewards::default() },
            FLOOR => Rewards { kind: FLOOR, ..Rewards::default() },
            LOANS => Rewards { kind: LOANS, ..Rewards::default() },
            _ => Rewards::default(),
        }
    }

    /// Runs the holders' stream upto `now`, returns the new `acc`.
    fn advance(&mut self, now: i64) -> Result<u128> {
        let mut s = math::Stream {
            pot: self.pot,
            stream: self.stream,
            streamed: self.streamed,
            window_end: self.window_end,
            staked: self.staked,
            acc: self.acc,
        };
        s.advance(now).map_err(math_error)?;
        (self.pot, self.stream, self.streamed, self.window_end, self.staked, self.acc) = (s.pot, s.stream, s.streamed, s.window_end, s.staked, s.acc);
        Ok(s.acc)
    }

    /// Books the rewards' cut of a trade's `fee` (charged at `fee_bps`) and returns it, 0 on coins without rewards.
    fn collect(&mut self, fee: u64, fee_bps: u16, now: i64) -> Result<u64> {
        if self.kind == NO_REWARDS {
            return Ok(0);
        }
        let part = math::rewards_part(fee, fee_bps);
        if self.kind == HOLDERS {
            self.advance(now)?;
            self.pot = self.pot.checked_add(part).ok_or(CurveError::Overflow)?;
        }
        self.held = self.held.checked_add(part).ok_or(CurveError::Overflow)?;
        Ok(part)
    }
}

/// A pair coin's pair mint and its own boost, all zeros on SOL coins.
#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Pair {
    pub mint: Pubkey,
    pub boost: u64,
}

/// Variable tail of a curve account. Each part is only written when set so legacy curve accounts still fit:
/// the opening (6 bytes or nothing), the rewards, then the pair, with whatever comes before it written in full.
/// INIT_SPACE leaves the pair out, pair coins grow their account by it (`grow_for_pair`).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Tail {
    pub opening: Opening,
    pub rewards: Rewards,
    pub pair: Pair,
}

impl Space for Tail {
    const INIT_SPACE: usize = Opening::INIT_SPACE + Rewards::INIT_SPACE;
}

impl AnchorSerialize for Tail {
    fn serialize<W: Write>(&self, w: &mut W) -> IoResult<()> {
        if self.pair != Pair::default() {
            self.opening.write_full(w)?;
            self.rewards.serialize(w)?;
            return self.pair.serialize(w);
        }
        if self.rewards == Rewards::default() {
            return self.opening.serialize(w);
        }
        self.opening.write_full(w)?;
        self.rewards.serialize(w)
    }
}

impl AnchorDeserialize for Tail {
    fn deserialize_reader<R: Read>(r: &mut R) -> IoResult<Tail> {
        let opening = Opening::deserialize_reader(r)?;
        let mut first = [0u8; 1];
        if r.read(&mut first)? == 0 {
            return Ok(Tail { opening, ..Tail::default() });
        }
        let rewards = Rewards::deserialize_reader(&mut (&first[..]).chain(&mut *r))?;
        // same as the opening, nothing left = no pair
        let mut b = [0u8; Pair::INIT_SPACE];
        let pair = match r.read(&mut b)? {
            0 => Pair::default(),
            Pair::INIT_SPACE => Pair::deserialize(&mut &b[..])?,
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        Ok(Tail { opening, rewards, pair })
    }
}

/// A swap through the pair's program, sent by the relayer: its ix `data` with the input amount written in at
/// `amount_at`, and the last `accounts` of the remaining accounts are its own. `min_rate` = least out per RATE_ONE
/// in, the payment signs it.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, PartialEq, Eq, Debug)]
pub struct Route {
    pub data: Vec<u8>,
    pub amount_at: u16,
    pub accounts: u8,
    pub min_rate: u64,
}

impl Route {
    /// remaining accounts -> the payment's, the swap's
    fn split<'a, 'info>(&self, accounts: &'a [AccountInfo<'info>]) -> Result<(&'a [AccountInfo<'info>], &'a [AccountInfo<'info>])> {
        let n = self.accounts as usize;
        require!(n > 0 && n < accounts.len() && self.min_rate > 0, CurveError::BadRoute);
        Ok(accounts.split_at(accounts.len() - n))
    }

    fn rate_ok(&self, out: u64, spent: u64) -> bool {
        out as u128 * RATE_ONE as u128 >= spent as u128 * self.min_rate as u128
    }
}

#[program]
pub mod rings_curve {
    use super::*;

    /// Upgrade authority only. Sets our relayer: it sends creates, trades, hand ins and stakes, and is the only one
    /// for payouts and refills.
    pub fn set_relayer(ctx: Context<SetRelayer>, relayer: Pubkey) -> Result<()> {
        let config = &mut ctx.accounts.config;
        config.relayer = relayer;
        config.bump = ctx.bumps.config;
        emit!(RelayerSet { relayer });
        Ok(())
    }

    /// Upgrade authority only. Other relayers, trusted like ours for creates, trades, hand ins and stakes. Replaces
    /// the whole list, an empty one clears it.
    pub fn set_relayers(ctx: Context<SetRelayers>, relayers: Vec<Pubkey>) -> Result<()> {
        require!(relayers.len() <= MAX_RELAYERS, CurveError::TooManyRelayers);
        ctx.accounts.config.others = Relayers(relayers.clone());
        emit!(RelayersSet { relayers });
        Ok(())
    }

    /// New coin paid by `payment`, the creator's ring transfer of SOL into the curve's vault. The vault keeps its rent,
    /// the rest pays the relayer back for the accounts and the tx. `launch` goes last so calls without it still work,
    /// with a CREATOR payee the payment has to sign the key. Unlike `create_and_buy` it doesn't open the pool's vault
    /// for the mint, which the first buy deposits into: clients send the pool's CREATE_SPL_INTERFACE in the same tx.
    pub fn create<'info>(
        ctx: Context<'info, Create<'info>>,
        name: String,
        symbol: String,
        uri: String,
        payment: Vec<u8>,
        launch: Launch,
    ) -> Result<()> {
        match launch.creator() {
            Some(key) => check_terms(CREATE_TERMS, (ctx.accounts.mint.key(), key), &payment)?,
            None => no_terms(&payment)?,
        }
        make_coin(ctx.accounts, &ctx.bumps, ctx.remaining_accounts, name, symbol, uri, &payment, launch, 0, None)
    }

    /// `create` plus the creator's first buy of `buy` lamports in the same ix, before anyone else can trade. Pays the
    /// base fee even if there's an opening. `payment` covers both and signs `buy`, `to` and the creator key if any.
    /// Refused if the buy would bond. Also opens the pool's vault for the mint, `spl_bump` is its bump.
    pub fn create_and_buy<'info>(
        ctx: Context<'info, CreateAndBuy<'info>>,
        name: String,
        symbol: String,
        uri: String,
        buy: u64,
        to: RingRecipient,
        spl_bump: u8,
        payment: Vec<u8>,
        launch: Launch,
    ) -> Result<()> {
        require!(buy != 0, CurveError::TooSmall);
        let terms = (ctx.accounts.create.mint.key(), ctx.accounts.tree.key(), buy, &to, None::<&RingRecipient>);
        match launch.creator() {
            Some(key) => check_terms(CREATE_BUY_TERMS, (terms, key), &payment)?,
            None => check_terms(CREATE_BUY_TERMS, terms, &payment)?,
        }
        make_coin(&mut ctx.accounts.create, &ctx.bumps.create, ctx.remaining_accounts, name, symbol, uri, &payment, launch, buy, None)?;
        let a = &ctx.accounts;
        open_pool_vault(a)?;

        let mut r = a.create.curve.reserves();
        let b = math::buy(&r, buy).map_err(math_error)?;
        require!(!b.bonds, CurveError::FirstBuyFills);
        r.apply_buy(&b).map_err(math_error)?;
        let c = &a.create;
        let mint = c.mint.key();
        let from = Source::Tokens {
            bump: spl_bump,
            curve: c.curve.to_account_info(),
            token_program: c.token_program.to_account_info(),
            mint: c.mint.to_account_info(),
            vault: c.token_vault.to_account_info(),
            pool_tokens: a.pool_tokens.to_account_info(),
        };
        ring_deposit(&c.pool_program, &a.tree, &a.ring_config, from, b.tokens_out, &to, &[CURVE_SEED, mint.as_ref(), &[ctx.bumps.create.curve]])?;

        let c = &mut ctx.accounts.create;
        c.token_vault.reload()?;
        require!(c.token_vault.amount == math::TOTAL_SUPPLY - b.tokens_out, CurveError::BadPayment);
        c.curve.record(&r, math::TOTAL_SUPPLY, b.fee, true, b.sol_in, b.tokens_out, 0, false)
    }

    /// Upgrade authority only. Creates our ring config in the pool with `authority` as the ring authority (it can
    /// pause the ring). The pool activates it if its protocol config allows anyone's rings.
    pub fn init_ring(ctx: Context<InitRing>) -> Result<()> {
        let a = &ctx.accounts;
        let mut data = Vec::with_capacity(65);
        data.push(CREATE_RING_CONFIG);
        data.extend_from_slice(crate::ID.as_ref());
        data.extend_from_slice(a.authority.key().as_ref());
        let ix = Instruction {
            program_id: POOL_PROGRAM,
            accounts: vec![
                AccountMeta::new(a.payer.key(), true),
                AccountMeta::new_readonly(a.protocol_config.key(), false),
                AccountMeta::new(RING_CONFIG, true),
                AccountMeta::new_readonly(a.system_program.key(), false),
            ],
            data,
        };
        invoke_signed(
            &ix,
            &[
                a.payer.to_account_info(),
                a.protocol_config.to_account_info(),
                a.ring_config.to_account_info(),
                a.system_program.to_account_info(),
                a.pool_program.to_account_info(),
            ],
            &[&[RING_AUTH_SEED, &[RING_AUTH_BUMP]]],
        )?;
        return Ok(());
    }

    /// Buy with `payment`, the trader's ring transfer of SOL into the curve's vault. `relay_fee` goes to the relayer,
    /// the rest buys at curve price into the ring for `to`, a bonding buy's unused SOL goes back in for `refund`.
    /// Payment signs `to`, `refund` and `relay_fee` (not `min_tokens_out`). `spl_bump`: the pool vault's bump.
    pub fn buy<'info>(
        ctx: Context<'info, TradeRing<'info>>,
        min_tokens_out: u64,
        to: RingRecipient,
        refund: Option<RingRecipient>,
        spl_bump: u8,
        relay_fee: u64,
        payment: Vec<u8>,
    ) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        check_terms(BUY_TERMS, (ctx.accounts.mint.key(), ctx.accounts.tree.key(), relay_fee, &to, refund.as_ref()), &payment)?;
        let sol_before = ctx.accounts.sol_vault.lamports();
        let tokens_before = ctx.accounts.token_vault.amount;
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, None)?;
        ctx.accounts.token_vault.reload()?;
        require!(ctx.accounts.token_vault.amount == tokens_before, CurveError::BadPayment);
        let paid = ctx.accounts.sol_vault.lamports().checked_sub(sol_before).ok_or(CurveError::BadPayment)?;
        require!(paid > 0, CurveError::BadPayment);
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < paid, CurveError::BadRelayFee);
        let spend = paid - relay_fee;

        let mut r = ctx.accounts.curve.trading(Clock::get()?.unix_timestamp);
        let b = math::buy(&r, spend).map_err(math_error)?;
        require!(b.tokens_out >= min_tokens_out, CurveError::Slippage);
        r.apply_buy(&b).map_err(math_error)?;
        // only > 0 on the buy that bonds
        let back = spend - b.sol_in;

        let a = &ctx.accounts;
        a.deposit(a.tokens_from(spl_bump), b.tokens_out, &to)?;
        if back > 0 {
            let refund = refund.as_ref().ok_or(CurveError::NoRefundRecipient)?;
            a.deposit(a.sol_from(), back, refund)?;
        }
        a.pay_relayer(relay_fee)?;

        ctx.accounts.token_vault.reload()?;
        require!(
            Some(ctx.accounts.token_vault.amount) == tokens_before.checked_sub(b.tokens_out)
                && Some(ctx.accounts.sol_vault.lamports()) == sol_before.checked_add(b.sol_in),
            CurveError::BadPayment
        );
        let supply = ctx.accounts.mint.supply;
        ctx.accounts.curve.record(&r, supply, b.fee, true, b.sol_in, b.tokens_out, relay_fee, b.bonds)
    }

    /// Sell whatever `payment` (the trader's ring transfer) lands in the curve's token account. `relay_fee` of the SOL
    /// goes to the relayer, the rest into the ring for `to`. Payment signs `to` and `relay_fee`.
    pub fn sell<'info>(ctx: Context<'info, TradeRing<'info>>, min_sol_out: u64, to: RingRecipient, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        check_terms(SELL_TERMS, (ctx.accounts.mint.key(), ctx.accounts.tree.key(), relay_fee, &to, None::<&RingRecipient>), &payment)?;
        let sol_before = ctx.accounts.sol_vault.lamports();
        let tokens_before = ctx.accounts.token_vault.amount;
        let into = ctx.accounts.token_vault.key();
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, Some(into))?;
        require!(ctx.accounts.sol_vault.lamports() == sol_before, CurveError::BadPayment);
        ctx.accounts.token_vault.reload()?;
        let tokens_in = ctx.accounts.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens_in > 0, CurveError::BadPayment);

        let mut r = ctx.accounts.curve.trading(Clock::get()?.unix_timestamp);
        let s = math::sell(&r, tokens_in).map_err(math_error)?;
        r.apply_sell(&s).map_err(math_error)?;
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < s.sol_out, CurveError::BadRelayFee);
        let out = s.sol_out - relay_fee;
        require!(out >= min_sol_out, CurveError::Slippage);

        let a = &ctx.accounts;
        a.deposit(a.sol_from(), out, &to)?;
        a.pay_relayer(relay_fee)?;
        require!(Some(ctx.accounts.sol_vault.lamports()) == sol_before.checked_sub(s.sol_out), CurveError::BadPayment);
        let supply = ctx.accounts.mint.supply;
        ctx.accounts.curve.record(&r, supply, s.fee, false, s.sol_out, tokens_in, relay_fee, false)
    }

    /// Floor coins only, curve or pool. Hands back whatever `payment` lands in the curve's token account for 98% of
    /// its share of the floor (`math::hand_in`) and burns it, the 2% left lifts everyones floor. `relay_fee` comes
    /// out of the SOL, the rest goes into the ring for `to`. Payment signs `to` and `relay_fee`.
    pub fn hand_in<'info>(ctx: Context<'info, HandIn<'info>>, min_sol_out: u64, to: RingRecipient, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(ctx.accounts.curve.tail.rewards.kind == FLOOR, CurveError::NoFloor);
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        check_terms(HAND_IN_TERMS, (ctx.accounts.mint.key(), ctx.accounts.tree.key(), relay_fee, &to, None::<&RingRecipient>), &payment)?;
        let sol_before = ctx.accounts.sol_vault.lamports();
        let tokens_before = ctx.accounts.token_vault.amount;
        let into = ctx.accounts.token_vault.key();
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, Some(into))?;
        require!(ctx.accounts.sol_vault.lamports() == sol_before, CurveError::BadPayment);
        ctx.accounts.token_vault.reload()?;
        let tokens = ctx.accounts.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens > 0, CurveError::BadPayment);

        // share is out of the whole supply, curve and pool tokens included, so the floor can always pay everyone
        let supply = ctx.accounts.mint.supply;
        let sol = math::hand_in(ctx.accounts.curve.tail.rewards.held, supply, tokens).map_err(math_error)?;
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < sol, CurveError::BadRelayFee);
        let out = sol - relay_fee;
        require!(out >= min_sol_out, CurveError::Slippage);

        let a = &ctx.accounts;
        let mint = a.mint.key();
        token::burn(
            CpiContext::new_with_signer(
                a.token_program.key(),
                token::Burn { mint: a.mint.to_account_info(), from: a.token_vault.to_account_info(), authority: a.curve.to_account_info() },
                &[&[CURVE_SEED, mint.as_ref(), &[a.curve.bump]]],
            ),
            tokens,
        )?;
        let from = Source::Sol { vault: a.sol_vault.to_account_info(), system: a.system_program.to_account_info(), pool_sol: a.pool_sol.to_account_info() };
        ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, out, &to, &[SOL_SEED, mint.as_ref(), &[a.curve.vault_bump]])?;
        vault_pay(&a.system_program, &a.sol_vault, &a.relayer, &mint, a.curve.vault_bump, relay_fee)?;
        ctx.accounts.token_vault.reload()?;
        require!(
            ctx.accounts.token_vault.amount == tokens_before && Some(ctx.accounts.sol_vault.lamports()) == sol_before.checked_sub(sol),
            CurveError::BadPayment
        );

        let now = Clock::get()?.unix_timestamp;
        let rewards = &mut ctx.accounts.curve.tail.rewards;
        rewards.held = rewards.held.checked_sub(sol).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(out);
        rewards.claims = rewards.claims.saturating_add(1);
        let floor = rewards.held;
        emit!(HandedIn { mint, tokens, sol: out, fee: relay_fee, floor, supply: supply - tokens, time: now });
        Ok(())
    }

    /// Loans coins only, curve or pool. Locks whatever `payment` lands in the curve's token account under the loan
    /// `key` owns and lends 98% of their share of the pot (`math::loan`) into the ring for `to`. No deadline and no
    /// interest, the same SOL back unlocks them (`repay`) and if it never comes they just stay locked. The holder
    /// funds the loan pda with an exit first, at least rent + `relay_fee`, all of it comes back on repay but the fee.
    /// Payment signs `to`, `key` and `relay_fee`, and `key` signs the tx so nobody else opens a loan on that SOL.
    pub fn borrow<'info>(ctx: Context<'info, Borrow<'info>>, min_sol_out: u64, to: RingRecipient, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        let tokens = ctx.accounts.lock(relay_fee, &to, &payment, ctx.remaining_accounts)?;
        let a = &ctx.accounts;
        let r = a.curve.tail.rewards;
        let sol = math::loan(r.held, r.paid, a.mint.supply, tokens).map_err(math_error)?;
        require!(sol >= min_sol_out, CurveError::Slippage);
        let mint = a.mint.key();
        let before = a.sol_vault.lamports();
        let from = Source::Sol { vault: a.sol_vault.to_account_info(), system: a.system_program.to_account_info(), pool_sol: a.pool_sol.to_account_info() };
        ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, sol, &to, &[SOL_SEED, mint.as_ref(), &[a.curve.vault_bump]])?;
        require!(Some(ctx.accounts.sol_vault.lamports()) == before.checked_sub(sol), CurveError::BadPayment);
        let bump = ctx.bumps.loan;
        ctx.accounts.open(tokens, sol, relay_fee, bump)
    }

    /// Pays a loan back, its key signs. `payment` brings exactly what it lent into the SOL vault, then the tokens go
    /// back into the ring for `tokens_to` and the loan's lamports less `relay_fee` for `sol_to`. `spl_bump` = bump of
    /// the pool's vault for this mint. Payment signs the loan's key so it can't pay for anything else.
    pub fn repay<'info>(ctx: Context<'info, Repay<'info>>, tokens_to: RingRecipient, sol_to: RingRecipient, spl_bump: u8, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        ctx.accounts.check(relay_fee, &payment)?;
        let a = &ctx.accounts;
        let (sol_before, tokens_before) = (a.sol_vault.lamports(), a.token_vault.amount);
        ring_call(&a.pool_program, ctx.remaining_accounts, &payment, None)?;
        ctx.accounts.token_vault.reload()?;
        let a = &ctx.accounts;
        require!(a.token_vault.amount == tokens_before && a.sol_vault.lamports().checked_sub(sol_before) == Some(a.loan.owed), CurveError::BadPayment);
        ctx.accounts.close(&tokens_to, &sol_to, spl_bump, relay_fee)
    }

    /// SOL out of the ring to `to`. `payment` withdraws into `to`'s exit vault, so the proof itself names the wallet.
    /// Relayer gets `relay_fee`, `to` the rest. Top level only (no cpi), so a member finds it in the program's own ixs.
    pub fn exit<'info>(ctx: Context<'info, ExitRing<'info>>, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(get_stack_height() == TRANSACTION_LEVEL_STACK_HEIGHT, CurveError::CalledByProgram);
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        let before = ctx.accounts.exit_vault.lamports();
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, None)?;
        let landed = ctx.accounts.exit_vault.lamports().checked_sub(before).ok_or(CurveError::BadPayment)?;
        require!(landed > 0, CurveError::BadPayment);
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < landed, CurveError::BadRelayFee);
        // msg!("exit landed {} fee {}", landed, relay_fee);
        let a = &ctx.accounts;
        let to_key = a.to.key().clone();
        let bump = [ctx.bumps.exit_vault];
        let seeds: &[&[&[u8]]] = &[&[EXIT_SEED, to_key.as_ref(), &bump]];
        for (dest, amount) in [(a.relayer.to_account_info(), relay_fee), (a.to.to_account_info(), landed - relay_fee)] {
            if amount > 0 {
                system_program::transfer(
                    CpiContext::new_with_signer(a.system_program.key(), system_program::Transfer { from: a.exit_vault.to_account_info(), to: dest }, seeds),
                    amount,
                )?;
            }
        }
        Ok(())
    }

    /// Anyone can send it. Buys and burns a bonded coin from its own pool with reserve SOL no sale could take out, as
    /// much as the pace has reached since bonding. The last one moves whats left of that SOL to the platform fees.
    pub fn boost(ctx: Context<BoostPool>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let a = &ctx.accounts;
        let mut r = a.curve.reserves();
        let elasped = now.saturating_sub(a.curve.bonded_at).max(0) as u64;
        let b = math::boost_of(&r, a.mint.supply, elasped, a.curve.boost_total()).map_err(math_error)?.ok_or(CurveError::NothingToBoost)?;
        r.apply_boost(&b).map_err(math_error)?;
        let mint_key = a.mint.key();
        token::burn(
            CpiContext::new_with_signer(
                a.token_program.key(),
                token::Burn { mint: a.mint.to_account_info(), from: a.token_vault.to_account_info(), authority: a.curve.to_account_info() },
                &[&[CURVE_SEED, mint_key.as_ref(), &[a.curve.bump]]],
            ),
            b.burned,
        )?;
        let supply = a.mint.supply - b.burned;
        let c = &mut ctx.accounts.curve;
        c.store(&r);
        c.fees_owed = c.fees_owed.checked_add(b.rest).ok_or(CurveError::Overflow)?;
        emit!(BoostEvent {
            mint: mint_key,
            sol: b.sol,
            burned: b.burned,
            rest: b.rest,
            base_sol: r.base_sol,
            sol_reserve: r.sol_reserve,
            pool_tokens: r.pool_tokens,
            supply,
            market_cap: r.market_cap(supply),
            time: now,
        });
        Ok(())
    }

    /// Stake the tokens `payment` pulls out of the ring (only on coins that pay stakers). `key` signs and owns the
    /// stake, `head` is the hash of its payout record chain (see `link`). The holder pre-funds the stake pda with an
    /// exit, at least rent + `relay_fee`, extra is refill float. All but the fee comes back on unstake.
    /// Payment signs `key`, `head` and `relay_fee`.
    pub fn stake<'info>(ctx: Context<'info, StakeRing<'info>>, head: [u8; 32], relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(ctx.accounts.curve.tail.rewards.kind == HOLDERS, CurveError::NotForHolders);
        require!(relay_fee > 0 && relay_fee <= MAX_RELAY_FEE, CurveError::BadRelayFee);
        // stake pda has to be pre-funded, else the relayer ends up paying the rent. init tops a short pda up to rent,
        // so this only catches that because relay_fee > 0
        let rent = Rent::get()?.minimum_balance(8 + Stake::INIT_SPACE);
        let stake_info = ctx.accounts.stake.to_account_info();
        require!(stake_info.lamports() >= rent + relay_fee, CurveError::Unfunded);
        let (mint, key) = (ctx.accounts.mint.key(), ctx.accounts.key.key());
        check_terms(STAKE_TERMS, (mint, relay_fee, key, head), &payment)?;
        let tokens_before = ctx.accounts.token_vault.amount;
        let into = ctx.accounts.token_vault.key();
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, Some(into))?;
        ctx.accounts.token_vault.reload()?;
        let tokens = ctx.accounts.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens >= MIN_STAKE, CurveError::TooSmall);
        stake_info.sub_lamports(relay_fee)?;
        ctx.accounts.relayer.add_lamports(relay_fee)?;

        let now = Clock::get()?.unix_timestamp;
        let rewards = &mut ctx.accounts.curve.tail.rewards;
        let acc = rewards.advance(now)?;
        rewards.staked = rewards.staked.checked_add(tokens).ok_or(CurveError::Overflow)?;
        rewards.stakes = rewards.stakes.saturating_add(1);
        let staked = rewards.staked;
        ctx.accounts.stake.set_inner(Stake {
            mint,
            key,
            tokens,
            acc,
            owed: 0,
            fee_due: 0,
            head,
            payouts: 0,
            paid: 0,
            paid_window: 0,
            created_at: now,
            bump: ctx.bumps.stake,
        });
        emit!(StakeEvent { mint, key, tokens, staked, time: now });
        Ok(())
    }

    /// Relayer only. Pays a stake's earnings into the ring for its next record, at most once per clock hour, minus
    /// `relay_fee`, any `fee_due` and a small top up of the stake's refill float. `next` = hash of the records after
    /// `record`, all zeros after the last.
    pub fn payout<'info>(ctx: Context<'info, PayoutRing<'info>>, record: RingRecipient, next: [u8; 32], relay_fee: u64) -> Result<()> {
        require!(relay_fee <= MAX_PAYOUT_FEE, CurveError::BadRelayFee);
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        require!(link(&record, &next)? == ctx.accounts.stake.head, CurveError::BadRecord);
        let now = Clock::get()?.unix_timestamp;
        let window = math::window_end(now);
        require!(ctx.accounts.stake.paid_window < window, CurveError::PaidThisHour);
        let acc = ctx.accounts.curve.tail.rewards.advance(now)?;
        let stake = &mut ctx.accounts.stake;
        stake.settle(acc)?;
        let owed = stake.owed;
        let costs = relay_fee.checked_add(stake.fee_due).ok_or(CurveError::Overflow)?;
        require!(owed >= PAYOUT_MIN && owed > costs, CurveError::TooLittle);
        let stake_info = stake.to_account_info();
        // float top up: never more than one refill fee or half of whats left
        let kept = REFILL_SOL.saturating_sub(spare(&stake_info)?).min(MAX_PAYOUT_FEE).min((owed - costs) / 2);
        let amount = owed - costs - kept;
        // msg!("payout {} kept {} costs {}", amount, kept, costs);
        let a = &ctx.accounts;
        let mint = a.curve.mint;
        let from = Source::Sol { vault: a.sol_vault.to_account_info(), system: a.system_program.to_account_info(), pool_sol: a.pool_sol.to_account_info() };
        ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, amount, &record, &[SOL_SEED, mint.as_ref(), &[a.curve.vault_bump]])?;
        vault_pay(&a.system_program, &a.sol_vault, &a.relayer, &mint, a.curve.vault_bump, costs)?;
        vault_pay(&a.system_program, &a.sol_vault, &stake_info, &mint, a.curve.vault_bump, kept)?;

        let stake = &mut ctx.accounts.stake;
        let index = stake.payouts;
        stake.owed = 0;
        stake.fee_due = 0;
        stake.head = next;
        stake.payouts = stake.payouts.saturating_add(1);
        stake.paid = stake.paid.saturating_add(amount);
        stake.paid_window = window;
        let key = stake.key;
        let rewards = &mut ctx.accounts.curve.tail.rewards;
        rewards.held = rewards.held.checked_sub(owed).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(amount);
        emit!(PayoutEvent { mint, key, index, amount, fee: costs, time: now });
        Ok(())
    }

    /// New payout records for a stake from its next payout on, `head` = their hash (`link`). Stake key signs, the
    /// config relayer sends it and takes `relay_fee` out of the float. Whatever the float can't cover goes on
    /// `fee_due` untill the next payout, capped at one refill's fee.
    pub fn refill(ctx: Context<Refill>, head: [u8; 32], relay_fee: u64) -> Result<()> {
        require!(relay_fee <= MAX_PAYOUT_FEE, CurveError::BadRelayFee);
        let stake_info = ctx.accounts.stake.to_account_info();
        let paid = relay_fee.min(spare(&stake_info)?);
        stake_info.sub_lamports(paid)?;
        ctx.accounts.relayer.add_lamports(paid)?;
        let stake = &mut ctx.accounts.stake;
        if paid < relay_fee {
            stake.fee_due = stake.fee_due.checked_add(relay_fee - paid).ok_or(CurveError::Overflow)?;
            require!(stake.fee_due <= MAX_PAYOUT_FEE, CurveError::EarnFirst);
        }
        stake.head = head;
        emit!(Refilled { mint: stake.mint, key: stake.key, fee: relay_fee });
        Ok(())
    }

    /// Close a stake, its key signs. Tokens go back into the ring for `tokens_to`. Earnings + the stake's lamports,
    /// minus `fee_due` (to the config relayer) and `relay_fee` (to whoever sends it), go in for `sol_to`.
    /// `spl_bump` = bump of the pool's vault for this mint.
    pub fn unstake<'info>(ctx: Context<'info, Unstake<'info>>, tokens_to: RingRecipient, sol_to: RingRecipient, spl_bump: u8, relay_fee: u64) -> Result<()> {
        require!(relay_fee <= MAX_PAYOUT_FEE, CurveError::BadRelayFee);
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        let now = Clock::get()?.unix_timestamp;
        let acc = ctx.accounts.curve.tail.rewards.advance(now)?;
        let stake = &mut ctx.accounts.stake;
        stake.settle(acc)?;
        let (key, tokens, owed, due, bump) = (stake.key, stake.tokens, stake.owed, stake.fee_due, stake.bump);
        let fees = due.checked_add(relay_fee).ok_or(CurveError::Overflow)?;
        let stake_info = stake.to_account_info();
        let lamports = stake_info.lamports();
        let out = owed.checked_add(lamports).and_then(|s| s.checked_sub(fees)).ok_or(CurveError::BadRelayFee)?;

        // stake lamports (rent too) go to the SOL vault and back out with the earnings. Has to be a real transfer,
        // the pool cpis bellow would see a direct lamport edit half done
        let a = &ctx.accounts;
        let mint = a.mint.key();
        stake_info.resize(0)?;
        stake_info.assign(&system_program::ID);
        system_program::transfer(
            CpiContext::new_with_signer(
                a.system_program.key(),
                system_program::Transfer { from: stake_info, to: a.sol_vault.to_account_info() },
                &[&[STAKE_SEED, mint.as_ref(), key.as_ref(), &[bump]]],
            ),
            lamports,
        )?;
        let tokens_before = a.token_vault.amount;
        let from = Source::Tokens {
            bump: spl_bump,
            curve: a.curve.to_account_info(),
            token_program: a.token_program.to_account_info(),
            mint: a.mint.to_account_info(),
            vault: a.token_vault.to_account_info(),
            pool_tokens: a.pool_tokens.to_account_info(),
        };
        ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, tokens, &tokens_to, &[CURVE_SEED, mint.as_ref(), &[a.curve.bump]])?;
        if out > 0 {
            let from = Source::Sol { vault: a.sol_vault.to_account_info(), system: a.system_program.to_account_info(), pool_sol: a.pool_sol.to_account_info() };
            ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, out, &sol_to, &[SOL_SEED, mint.as_ref(), &[a.curve.vault_bump]])?;
        }
        vault_pay(&a.system_program, &a.sol_vault, &a.due_to, &mint, a.curve.vault_bump, due)?;
        vault_pay(&a.system_program, &a.sol_vault, &a.relayer, &mint, a.curve.vault_bump, relay_fee)?;
        ctx.accounts.token_vault.reload()?;
        require!(Some(ctx.accounts.token_vault.amount) == tokens_before.checked_sub(tokens), CurveError::BadPayment);

        let rewards = &mut ctx.accounts.curve.tail.rewards;
        rewards.staked = rewards.staked.checked_sub(tokens).ok_or(CurveError::Overflow)?;
        rewards.stakes = rewards.stakes.saturating_sub(1);
        rewards.held = rewards.held.checked_sub(owed).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(owed.saturating_sub(fees));
        let staked = rewards.staked;
        emit!(UnstakeEvent { mint, key, tokens, amount: out, fee: fees, staked, time: now });
        Ok(())
    }

    /// Creator rewards into the ring for `to`, minus `relay_fee` for whoever sends it. The coin's creator key signs.
    pub fn claim_creator<'info>(ctx: Context<'info, CreatorClaim<'info>>, to: RingRecipient, relay_fee: u64) -> Result<()> {
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        let held = ctx.accounts.curve.tail.rewards.held;
        require!(held > 0, CurveError::NothingOwed);
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < held, CurveError::BadRelayFee);
        let amount = held - relay_fee;
        let now = Clock::get()?.unix_timestamp;

        let a = &ctx.accounts;
        let mint = a.curve.mint;
        let from = Source::Sol { vault: a.sol_vault.to_account_info(), system: a.system_program.to_account_info(), pool_sol: a.pool_sol.to_account_info() };
        ring_deposit(&a.pool_program, &a.tree, &a.ring_config, from, amount, &to, &[SOL_SEED, mint.as_ref(), &[a.curve.vault_bump]])?;
        vault_pay(&a.system_program, &a.sol_vault, &a.relayer, &mint, a.curve.vault_bump, relay_fee)?;

        let rewards = &mut ctx.accounts.curve.tail.rewards;
        let index = rewards.claims;
        rewards.held = 0;
        rewards.claims = rewards.claims.saturating_add(1);
        rewards.paid = rewards.paid.saturating_add(amount);
        emit!(CreatorClaimed { mint, index, amount, fee: relay_fee, time: now });
        Ok(())
    }

    /// Upgrade authority only. Sends the curve's unclaimed platform fees to `to`, any address.
    pub fn claim_fees(ctx: Context<ClaimFees>) -> Result<()> {
        require!(!ctx.accounts.curve.paired(), CurveError::PairCoin);
        let amount = ctx.accounts.curve.fees_owed;
        require!(amount > 0, CurveError::NothingOwed);
        let a = &ctx.accounts;
        let mint_key = a.curve.mint.clone();
        let vault_bump = [a.curve.vault_bump];
        let vault_seeds: &[&[&[u8]]] = &[&[SOL_SEED, mint_key.as_ref(), &vault_bump]];
        system_program::transfer(
            CpiContext::new_with_signer(
                a.system_program.key(),
                system_program::Transfer { from: a.sol_vault.to_account_info(), to: a.to.to_account_info() },
                vault_seeds,
            ),
            amount,
        )?;
        ctx.accounts.curve.fees_owed = 0;
        emit!(FeesClaimed { mint: mint_key, amount, to: ctx.accounts.to.key() });
        Ok(())
    }

    /// Upgrade authority only. Sets the pair coin `mint`: the program its trades swap through, the curve shape and
    /// boost its new coins get (amounts in its units) and its fee caps. `pool_bump` = the pool's vault bump for it.
    /// Opens the route's account for the mint too.
    #[allow(clippy::too_many_arguments)]
    pub fn set_pair(
        ctx: Context<SetPair>,
        swap_program: Pubkey,
        pool_bump: u8,
        base: u64,
        tokens_end: u64,
        curve_tokens: u64,
        boost: u64,
        max_relay_fee: u64,
        max_payout_fee: u64,
        payout_min: u64,
    ) -> Result<()> {
        let mint = ctx.accounts.mint.key();
        require!(mint != native_mint::ID && swap_program != Pubkey::default() && swap_program != crate::ID, CurveError::BadPair);
        // the boost can only spend what no sale ever takes out
        let stuck = math::stuck(base, tokens_end, curve_tokens).ok_or(CurveError::BadPair)?;
        require!(boost > 0 && boost < stuck, CurveError::BadPair);
        ctx.accounts.pair.set_inner(PairConfig {
            mint,
            swap_program,
            pool_bump,
            base,
            tokens_end,
            curve_tokens,
            boost,
            max_relay_fee,
            max_payout_fee,
            payout_min,
            bump: ctx.bumps.pair,
        });
        emit!(PairSet { mint, swap_program, base, tokens_end, curve_tokens, boost });
        Ok(())
    }

    /// `create` for a coin paired with `pair`'s mint, curve on the pair's shape. Same payment and `launch`, with a
    /// creator key the payment signs it and the pair mint. Opens the coin's pair vault too.
    pub fn create_pair<'info>(
        ctx: Context<'info, CreatePair<'info>>,
        name: String,
        symbol: String,
        uri: String,
        payment: Vec<u8>,
        launch: Launch,
    ) -> Result<()> {
        let a = &mut *ctx.accounts;
        match launch.creator() {
            Some(key) => check_terms(CREATE_PAIR_TERMS, (a.create.mint.key(), a.pair_mint.key(), key), &payment)?,
            None => no_terms(&payment)?,
        }
        make_coin(&mut a.create, &ctx.bumps.create, ctx.remaining_accounts, name, symbol, uri, &payment, launch, 0, Some(&**a.pair))?;
        open_pair_vault(&a.create, &a.pair_mint, &a.pair_vault)?;
        grow_for_pair(&a.create)
    }

    /// `create_and_buy` for a pair coin. The first buy's `buy` lamports get swapped through `route` and buy in the
    /// pair coin. Payment signs `buy`, `to`, the route's `min_rate` and the creator key if any.
    #[allow(clippy::too_many_arguments)]
    pub fn create_and_buy_pair<'info>(
        ctx: Context<'info, CreateAndBuyPair<'info>>,
        name: String,
        symbol: String,
        uri: String,
        buy: u64,
        to: RingRecipient,
        spl_bump: u8,
        route: Route,
        payment: Vec<u8>,
        launch: Launch,
    ) -> Result<()> {
        require!(buy != 0, CurveError::TooSmall);
        let terms = (ctx.accounts.cb.create.mint.key(), ctx.accounts.cb.tree.key(), buy, &to, route.min_rate);
        match launch.creator() {
            Some(key) => check_terms(CREATE_BUY_PAIR_TERMS, (terms, key), &payment)?,
            None => check_terms(CREATE_BUY_PAIR_TERMS, terms, &payment)?,
        }
        let (ring, swap_accounts) = route.split(ctx.remaining_accounts)?;
        let a = &mut *ctx.accounts;
        make_coin(&mut a.cb.create, &ctx.bumps.cb.create, ring, name, symbol, uri, &payment, launch, buy, Some(&**a.pair))?;
        open_pair_vault(&a.cb.create, &a.pair_mint, &a.pair_vault)?;
        grow_for_pair(&a.cb.create)?;
        open_pool_vault(&a.cb)?;

        let a = &ctx.accounts;
        let c = &a.cb.create;
        let mint = c.mint.key();
        let swap = Swap {
            program: &a.swap_program,
            route: &a.route,
            route_bump: ctx.bumps.route,
            wsol: &a.wsol,
            wsol_bump: ctx.bumps.wsol,
            native_mint: &a.native_mint,
            relayer: &c.relayer,
            token_program: &c.token_program,
            system: &c.system_program,
        };
        let vault_bump = [ctx.bumps.cb.create.sol_vault];
        let got = swap.sol_in(&c.sol_vault, &[SOL_SEED, mint.as_ref(), &vault_bump], &a.pair_vault, buy, &route, swap_accounts)?;
        require!(route.rate_ok(got, buy), CurveError::BadRate);

        let mut r = c.curve.reserves();
        let b = math::buy(&r, got).map_err(math_error)?;
        require!(!b.bonds, CurveError::FirstBuyFills);
        r.apply_buy(&b).map_err(math_error)?;
        let from = Source::Tokens {
            bump: spl_bump,
            curve: c.curve.to_account_info(),
            token_program: c.token_program.to_account_info(),
            mint: c.mint.to_account_info(),
            vault: c.token_vault.to_account_info(),
            pool_tokens: a.cb.pool_tokens.to_account_info(),
        };
        ring_deposit(&c.pool_program, &a.cb.tree, &a.cb.ring_config, from, b.tokens_out, &to, &[CURVE_SEED, mint.as_ref(), &[ctx.bumps.cb.create.curve]])?;
        emit!(Swapped { mint, buy: true, sol: buy, pair: got });

        let c = &mut ctx.accounts.cb.create;
        c.token_vault.reload()?;
        require!(c.token_vault.amount == math::TOTAL_SUPPLY - b.tokens_out, CurveError::BadPayment);
        c.curve.record(&r, math::TOTAL_SUPPLY, b.fee, true, b.sol_in, b.tokens_out, 0, false)
    }

    /// `buy` for a pair coin. The SOL `payment` lands in the coin's vault, `relay_fee` goes to the relayer, `route`
    /// swaps the rest into the pair coin and that buys at curve price for `to`. The swap has to give at least the
    /// route's `min_rate`, which the payment signs with `to`, `refund` and `relay_fee`. A bonding buy's leftover goes
    /// back in for `refund`, in the pair coin. `spl_bump`: the pool vault's bump for the mint.
    #[allow(clippy::too_many_arguments)]
    pub fn buy_pair<'info>(
        ctx: Context<'info, PairTrade<'info>>,
        min_tokens_out: u64,
        to: RingRecipient,
        refund: Option<RingRecipient>,
        spl_bump: u8,
        relay_fee: u64,
        route: Route,
        payment: Vec<u8>,
    ) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        let t = &ctx.accounts.trade;
        check_terms(BUY_PAIR_TERMS, (t.mint.key(), t.tree.key(), relay_fee, &to, refund.as_ref(), route.min_rate), &payment)?;
        let (ring, swap_accounts) = route.split(ctx.remaining_accounts)?;
        let sol_before = t.sol_vault.lamports();
        let tokens_before = t.token_vault.amount;
        let pair_before = ctx.accounts.pair_vault.amount;
        ring_call(&t.pool_program, ring, &payment, None)?;
        ctx.accounts.trade.token_vault.reload()?;
        require!(ctx.accounts.trade.token_vault.amount == tokens_before, CurveError::BadPayment);
        let paid = ctx.accounts.trade.sol_vault.lamports().checked_sub(sol_before).ok_or(CurveError::BadPayment)?;
        require!(paid > 0, CurveError::BadPayment);
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < paid, CurveError::BadRelayFee);
        let spend = paid - relay_fee;

        let a = &ctx.accounts;
        a.trade.pay_relayer(relay_fee)?;
        let mint = a.trade.mint.key();
        let vault_bump = [a.trade.curve.vault_bump];
        let got = a.swap(&ctx.bumps).sol_in(&a.trade.sol_vault, &[SOL_SEED, mint.as_ref(), &vault_bump], &a.pair_vault.to_account_info(), spend, &route, swap_accounts)?;
        require!(route.rate_ok(got, spend), CurveError::BadRate);

        let mut r = a.trade.curve.trading(Clock::get()?.unix_timestamp);
        let b = math::buy(&r, got).map_err(math_error)?;
        require!(b.tokens_out >= min_tokens_out, CurveError::Slippage);
        r.apply_buy(&b).map_err(math_error)?;
        // only > 0 on the buy that bonds
        let back = got - b.sol_in;
        a.trade.deposit(a.trade.tokens_from(spl_bump), b.tokens_out, &to)?;
        if back > 0 {
            let refund = refund.as_ref().ok_or(CurveError::NoRefundRecipient)?;
            a.deposit_pair(back, refund)?;
        }
        emit!(Swapped { mint, buy: true, sol: spend, pair: got });

        let a = &mut *ctx.accounts;
        a.trade.token_vault.reload()?;
        a.pair_vault.reload()?;
        require!(
            Some(a.trade.token_vault.amount) == tokens_before.checked_sub(b.tokens_out)
                && Some(a.pair_vault.amount) == pair_before.checked_add(b.sol_in)
                && a.trade.sol_vault.lamports() == sol_before,
            CurveError::BadPayment
        );
        let supply = a.trade.mint.supply;
        a.trade.curve.record(&r, supply, b.fee, true, b.sol_in, b.tokens_out, relay_fee, b.bonds)
    }

    /// `sell` for a pair coin. Whatever `payment` lands in the curve's token account sells for the pair coin, `route`
    /// swaps that into SOL, `relay_fee` of it goes to the relayer and the rest into the ring for `to`. The swap has
    /// to give at least the route's `min_rate`, which the payment signs with `to` and `relay_fee`.
    pub fn sell_pair<'info>(
        ctx: Context<'info, PairTrade<'info>>,
        min_sol_out: u64,
        to: RingRecipient,
        relay_fee: u64,
        route: Route,
        payment: Vec<u8>,
    ) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        let t = &ctx.accounts.trade;
        check_terms(SELL_PAIR_TERMS, (t.mint.key(), t.tree.key(), relay_fee, &to, None::<&RingRecipient>, route.min_rate), &payment)?;
        let (ring, swap_accounts) = route.split(ctx.remaining_accounts)?;
        let sol_before = t.sol_vault.lamports();
        let tokens_before = t.token_vault.amount;
        let pair_before = ctx.accounts.pair_vault.amount;
        let into = t.token_vault.key();
        ring_call(&t.pool_program, ring, &payment, Some(into))?;
        require!(ctx.accounts.trade.sol_vault.lamports() == sol_before, CurveError::BadPayment);
        ctx.accounts.trade.token_vault.reload()?;
        let tokens_in = ctx.accounts.trade.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens_in > 0, CurveError::BadPayment);

        let a = &ctx.accounts;
        let mut r = a.trade.curve.trading(Clock::get()?.unix_timestamp);
        let s = math::sell(&r, tokens_in).map_err(math_error)?;
        r.apply_sell(&s).map_err(math_error)?;
        let got = a.sol_out(&ctx.bumps, s.sol_out, &route, swap_accounts)?;
        require!(route.rate_ok(got, s.sol_out), CurveError::BadRate);
        require!(relay_fee <= MAX_RELAY_FEE && relay_fee < got, CurveError::BadRelayFee);
        let out = got - relay_fee;
        require!(out >= min_sol_out, CurveError::Slippage);
        a.trade.deposit(a.trade.sol_from(), out, &to)?;
        a.trade.pay_relayer(relay_fee)?;
        emit!(Swapped { mint: a.trade.mint.key(), buy: false, sol: got, pair: s.sol_out });

        let a = &mut *ctx.accounts;
        a.pair_vault.reload()?;
        require!(
            a.trade.sol_vault.lamports() == sol_before && Some(a.pair_vault.amount) == pair_before.checked_sub(s.sol_out),
            CurveError::BadPayment
        );
        let supply = a.trade.mint.supply;
        a.trade.curve.record(&r, supply, s.fee, false, s.sol_out, tokens_in, relay_fee, false)
    }

    /// `hand_in` for a pair coin: the floor is in the pair coin and so is what it pays, into the ring for `to`.
    /// `relay_fee` too, under the pair's cap.
    pub fn hand_in_pair<'info>(ctx: Context<'info, HandInPair<'info>>, min_out: u64, to: RingRecipient, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        let h = &ctx.accounts.hand_in;
        require!(h.curve.tail.rewards.kind == FLOOR, CurveError::NoFloor);
        check_terms(HAND_IN_TERMS, (h.mint.key(), h.tree.key(), relay_fee, &to, None::<&RingRecipient>), &payment)?;
        let sol_before = h.sol_vault.lamports();
        let tokens_before = h.token_vault.amount;
        let pair_before = ctx.accounts.pair_vault.amount;
        let into = h.token_vault.key();
        ring_call(&h.pool_program, ctx.remaining_accounts, &payment, Some(into))?;
        let h = &mut ctx.accounts.hand_in;
        require!(h.sol_vault.lamports() == sol_before, CurveError::BadPayment);
        h.token_vault.reload()?;
        let tokens = h.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens > 0, CurveError::BadPayment);

        let supply = h.mint.supply;
        let amount = math::hand_in(h.curve.tail.rewards.held, supply, tokens).map_err(math_error)?;
        require!(relay_fee <= ctx.accounts.pair.max_relay_fee && relay_fee < amount, CurveError::BadRelayFee);
        let out = amount - relay_fee;
        require!(out >= min_out, CurveError::Slippage);

        let a = &ctx.accounts;
        let h = &a.hand_in;
        let mint = h.mint.key();
        let bump = [h.curve.bump];
        let seeds: &[&[u8]] = &[CURVE_SEED, mint.as_ref(), &bump];
        token::burn(
            CpiContext::new_with_signer(
                h.token_program.key(),
                token::Burn { mint: h.mint.to_account_info(), from: h.token_vault.to_account_info(), authority: h.curve.to_account_info() },
                &[seeds],
            ),
            tokens,
        )?;
        let from = Source::Tokens {
            bump: a.pair.pool_bump,
            curve: h.curve.to_account_info(),
            token_program: h.token_program.to_account_info(),
            mint: a.pair_mint.to_account_info(),
            vault: a.pair_vault.to_account_info(),
            pool_tokens: a.pool_pair.to_account_info(),
        };
        ring_deposit(&h.pool_program, &h.tree, &h.ring_config, from, out, &to, seeds)?;
        pair_pay(&h.token_program, &h.curve, &a.pair_mint, a.pair_vault.to_account_info(), a.relayer_pair.to_account_info(), relay_fee)?;

        let a = &mut *ctx.accounts;
        a.hand_in.token_vault.reload()?;
        a.pair_vault.reload()?;
        require!(
            a.hand_in.token_vault.amount == tokens_before
                && Some(a.pair_vault.amount) == pair_before.checked_sub(amount)
                && a.hand_in.sol_vault.lamports() == sol_before,
            CurveError::BadPayment
        );
        let now = Clock::get()?.unix_timestamp;
        let rewards = &mut a.hand_in.curve.tail.rewards;
        rewards.held = rewards.held.checked_sub(amount).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(out);
        rewards.claims = rewards.claims.saturating_add(1);
        let floor = rewards.held;
        emit!(HandedIn { mint, tokens, sol: out, fee: relay_fee, floor, supply: supply - tokens, time: now });
        Ok(())
    }

    /// `borrow` for a pair coin: the pot and so the loan are in the pair coin, the relay fee is still SOL from the
    /// loan pda.
    pub fn borrow_pair<'info>(ctx: Context<'info, BorrowPair<'info>>, min_out: u64, to: RingRecipient, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        let tokens = ctx.accounts.borrow.lock(relay_fee, &to, &payment, ctx.remaining_accounts)?;
        let a = &ctx.accounts;
        let b = &a.borrow;
        let r = b.curve.tail.rewards;
        let amount = math::loan(r.held, r.paid, b.mint.supply, tokens).map_err(math_error)?;
        require!(amount >= min_out, CurveError::Slippage);
        let mint = b.mint.key();
        let before = a.pair_vault.amount;
        let from = Source::Tokens {
            bump: a.pair.pool_bump,
            curve: b.curve.to_account_info(),
            token_program: b.token_program.to_account_info(),
            mint: a.pair_mint.to_account_info(),
            vault: a.pair_vault.to_account_info(),
            pool_tokens: a.pool_pair.to_account_info(),
        };
        ring_deposit(&b.pool_program, &b.tree, &b.ring_config, from, amount, &to, &[CURVE_SEED, mint.as_ref(), &[b.curve.bump]])?;
        ctx.accounts.pair_vault.reload()?;
        require!(Some(ctx.accounts.pair_vault.amount) == before.checked_sub(amount), CurveError::BadPayment);
        let bump = ctx.bumps.borrow.loan;
        ctx.accounts.borrow.open(tokens, amount, relay_fee, bump)
    }

    /// `repay` for a pair coin, `payment` brings the pair coin back into the pair vault. The loan's lamports and the
    /// relay fee stay SOL.
    pub fn repay_pair<'info>(
        ctx: Context<'info, RepayPair<'info>>,
        tokens_to: RingRecipient,
        sol_to: RingRecipient,
        spl_bump: u8,
        relay_fee: u64,
        payment: Vec<u8>,
    ) -> Result<()> {
        ctx.accounts.repay.check(relay_fee, &payment)?;
        let a = &ctx.accounts;
        let r = &a.repay;
        let (sol_before, tokens_before, pair_before) = (r.sol_vault.lamports(), r.token_vault.amount, a.pair_vault.amount);
        ring_call(&r.pool_program, ctx.remaining_accounts, &payment, Some(a.pair_vault.key()))?;
        ctx.accounts.repay.token_vault.reload()?;
        ctx.accounts.pair_vault.reload()?;
        let a = &ctx.accounts;
        require!(
            a.repay.token_vault.amount == tokens_before
                && a.repay.sol_vault.lamports() == sol_before
                && a.pair_vault.amount.checked_sub(pair_before) == Some(a.repay.loan.owed),
            CurveError::BadPayment
        );
        ctx.accounts.repay.close(&tokens_to, &sol_to, spl_bump, relay_fee)
    }

    /// `payout` for a pair coin's stake. Earnings are in the pair coin, so is `relay_fee` (under the pair's cap) and
    /// it covers any refill fee the stake still owes. No float top up, the float stays SOL.
    pub fn payout_pair<'info>(ctx: Context<'info, PayoutPair<'info>>, record: RingRecipient, next: [u8; 32], relay_fee: u64) -> Result<()> {
        let (cap, min) = (ctx.accounts.pair.max_payout_fee, ctx.accounts.pair.payout_min);
        require!(relay_fee <= cap, CurveError::BadRelayFee);
        let p = &mut ctx.accounts.payout;
        require!(link(&record, &next)? == p.stake.head, CurveError::BadRecord);
        let now = Clock::get()?.unix_timestamp;
        let window = math::window_end(now);
        require!(p.stake.paid_window < window, CurveError::PaidThisHour);
        let acc = p.curve.tail.rewards.advance(now)?;
        p.stake.settle(acc)?;
        let owed = p.stake.owed;
        require!(owed >= min && owed > relay_fee, CurveError::TooLittle);
        let amount = owed - relay_fee;

        let a = &ctx.accounts;
        let p = &a.payout;
        let mint = p.curve.mint;
        let bump = [p.curve.bump];
        let from = Source::Tokens {
            bump: a.pair.pool_bump,
            curve: p.curve.to_account_info(),
            token_program: a.token_program.to_account_info(),
            mint: a.pair_mint.to_account_info(),
            vault: a.pair_vault.to_account_info(),
            pool_tokens: a.pool_pair.to_account_info(),
        };
        ring_deposit(&p.pool_program, &p.tree, &p.ring_config, from, amount, &record, &[CURVE_SEED, mint.as_ref(), &bump])?;
        pair_pay(&a.token_program, &p.curve, &a.pair_mint, a.pair_vault.to_account_info(), a.relayer_pair.to_account_info(), relay_fee)?;

        let p = &mut ctx.accounts.payout;
        let stake = &mut p.stake;
        let index = stake.payouts;
        stake.owed = 0;
        stake.fee_due = 0;
        stake.head = next;
        stake.payouts = stake.payouts.saturating_add(1);
        stake.paid = stake.paid.saturating_add(amount);
        stake.paid_window = window;
        let key = stake.key;
        let rewards = &mut p.curve.tail.rewards;
        rewards.held = rewards.held.checked_sub(owed).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(amount);
        emit!(PayoutEvent { mint, key, index, amount, fee: relay_fee, time: now });
        Ok(())
    }

    /// `unstake` for a pair coin. Tokens go back in for `tokens_to`, earnings (pair coin) for `pair_to`, and the
    /// stake's lamports less `fee_due` and `relay_fee` (both SOL) for `sol_to`.
    pub fn unstake_pair<'info>(
        ctx: Context<'info, UnstakePair<'info>>,
        tokens_to: RingRecipient,
        pair_to: RingRecipient,
        sol_to: RingRecipient,
        spl_bump: u8,
        relay_fee: u64,
    ) -> Result<()> {
        require!(relay_fee <= MAX_PAYOUT_FEE, CurveError::BadRelayFee);
        let now = Clock::get()?.unix_timestamp;
        let u = &mut ctx.accounts.unstake;
        let acc = u.curve.tail.rewards.advance(now)?;
        let stake = &mut u.stake;
        stake.settle(acc)?;
        let (key, tokens, owed, due, bump) = (stake.key, stake.tokens, stake.owed, stake.fee_due, stake.bump);
        let fees = due.checked_add(relay_fee).ok_or(CurveError::Overflow)?;
        let stake_info = stake.to_account_info();
        let lamports = stake_info.lamports();
        let sol = lamports.checked_sub(fees).ok_or(CurveError::BadRelayFee)?;

        // same as unstake, the lamports go through the SOL vault
        let a = &ctx.accounts;
        let u = &a.unstake;
        let mint = u.mint.key();
        stake_info.resize(0)?;
        stake_info.assign(&system_program::ID);
        system_program::transfer(
            CpiContext::new_with_signer(
                u.system_program.key(),
                system_program::Transfer { from: stake_info, to: u.sol_vault.to_account_info() },
                &[&[STAKE_SEED, mint.as_ref(), key.as_ref(), &[bump]]],
            ),
            lamports,
        )?;
        let tokens_before = u.token_vault.amount;
        let pair_before = a.pair_vault.amount;
        let curve_bump = [u.curve.bump];
        let curve_seeds: &[&[u8]] = &[CURVE_SEED, mint.as_ref(), &curve_bump];
        let from = Source::Tokens {
            bump: spl_bump,
            curve: u.curve.to_account_info(),
            token_program: u.token_program.to_account_info(),
            mint: u.mint.to_account_info(),
            vault: u.token_vault.to_account_info(),
            pool_tokens: u.pool_tokens.to_account_info(),
        };
        ring_deposit(&u.pool_program, &u.tree, &u.ring_config, from, tokens, &tokens_to, curve_seeds)?;
        if owed > 0 {
            let from = Source::Tokens {
                bump: a.pair.pool_bump,
                curve: u.curve.to_account_info(),
                token_program: u.token_program.to_account_info(),
                mint: a.pair_mint.to_account_info(),
                vault: a.pair_vault.to_account_info(),
                pool_tokens: a.pool_pair.to_account_info(),
            };
            ring_deposit(&u.pool_program, &u.tree, &u.ring_config, from, owed, &pair_to, curve_seeds)?;
        }
        if sol > 0 {
            let from = Source::Sol { vault: u.sol_vault.to_account_info(), system: u.system_program.to_account_info(), pool_sol: u.pool_sol.to_account_info() };
            ring_deposit(&u.pool_program, &u.tree, &u.ring_config, from, sol, &sol_to, &[SOL_SEED, mint.as_ref(), &[u.curve.vault_bump]])?;
        }
        vault_pay(&u.system_program, &u.sol_vault, &u.due_to, &mint, u.curve.vault_bump, due)?;
        vault_pay(&u.system_program, &u.sol_vault, &u.relayer, &mint, u.curve.vault_bump, relay_fee)?;

        let a = &mut *ctx.accounts;
        a.unstake.token_vault.reload()?;
        a.pair_vault.reload()?;
        require!(
            Some(a.unstake.token_vault.amount) == tokens_before.checked_sub(tokens) && Some(a.pair_vault.amount) == pair_before.checked_sub(owed),
            CurveError::BadPayment
        );
        let rewards = &mut a.unstake.curve.tail.rewards;
        rewards.staked = rewards.staked.checked_sub(tokens).ok_or(CurveError::Overflow)?;
        rewards.stakes = rewards.stakes.saturating_sub(1);
        rewards.held = rewards.held.checked_sub(owed).ok_or(CurveError::Overflow)?;
        rewards.paid = rewards.paid.saturating_add(owed);
        let staked = rewards.staked;
        emit!(UnstakeEvent { mint, key, tokens, amount: owed, fee: fees, staked, time: now });
        Ok(())
    }

    /// `claim_creator` for a pair coin: the rewards in the pair coin into the ring for `to`, `relay_fee` too (under
    /// the pair's cap) for whoever sends it.
    pub fn claim_creator_pair<'info>(ctx: Context<'info, CreatorClaimPair<'info>>, to: RingRecipient, relay_fee: u64) -> Result<()> {
        let held = ctx.accounts.claim.curve.tail.rewards.held;
        require!(held > 0, CurveError::NothingOwed);
        require!(relay_fee <= ctx.accounts.pair.max_relay_fee && relay_fee < held, CurveError::BadRelayFee);
        let amount = held - relay_fee;
        let now = Clock::get()?.unix_timestamp;

        let a = &ctx.accounts;
        let c = &a.claim;
        let mint = c.curve.mint;
        let bump = [c.curve.bump];
        let from = Source::Tokens {
            bump: a.pair.pool_bump,
            curve: c.curve.to_account_info(),
            token_program: a.token_program.to_account_info(),
            mint: a.pair_mint.to_account_info(),
            vault: a.pair_vault.to_account_info(),
            pool_tokens: a.pool_pair.to_account_info(),
        };
        ring_deposit(&c.pool_program, &c.tree, &c.ring_config, from, amount, &to, &[CURVE_SEED, mint.as_ref(), &bump])?;
        pair_pay(&a.token_program, &c.curve, &a.pair_mint, a.pair_vault.to_account_info(), a.relayer_pair.to_account_info(), relay_fee)?;

        let rewards = &mut ctx.accounts.claim.curve.tail.rewards;
        let index = rewards.claims;
        rewards.held = 0;
        rewards.claims = rewards.claims.saturating_add(1);
        rewards.paid = rewards.paid.saturating_add(amount);
        emit!(CreatorClaimed { mint, index, amount, fee: relay_fee, time: now });
        Ok(())
    }

    /// Upgrade authority only. A pair coin's unclaimed platform fees, in the pair coin, to `to`.
    pub fn claim_fees_pair(ctx: Context<ClaimFeesPair>) -> Result<()> {
        let amount = ctx.accounts.curve.fees_owed;
        require!(amount > 0, CurveError::NothingOwed);
        let a = &ctx.accounts;
        pair_pay(&a.token_program, &a.curve, &a.pair_mint, a.pair_vault.to_account_info(), a.to.to_account_info(), amount)?;
        let mint = a.curve.mint;
        let to = a.to.key();
        ctx.accounts.curve.fees_owed = 0;
        emit!(FeesClaimed { mint, amount, to });
        Ok(())
    }

    /// The pair coin out of the ring to `to`. `payment` withdraws into the exit vault's token account, so the proof
    /// names the wallet. The sender gets `relay_fee` (under the pair's cap), `to`'s token account the rest, then the
    /// exit account closes and its rent goes back to the sender. Top level only, like `exit`.
    pub fn exit_pair<'info>(ctx: Context<'info, ExitPair<'info>>, relay_fee: u64, payment: Vec<u8>) -> Result<()> {
        require!(get_stack_height() == TRANSACTION_LEVEL_STACK_HEIGHT, CurveError::CalledByProgram);
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        let before = ctx.accounts.exit_tokens.amount;
        let into = ctx.accounts.exit_tokens.key();
        ring_call(&ctx.accounts.pool_program, ctx.remaining_accounts, &payment, Some(into))?;
        ctx.accounts.exit_tokens.reload()?;
        let landed = ctx.accounts.exit_tokens.amount.checked_sub(before).ok_or(CurveError::BadPayment)?;
        require!(landed > 0, CurveError::BadPayment);
        require!(relay_fee <= ctx.accounts.pair.max_relay_fee && relay_fee < landed, CurveError::BadRelayFee);

        let a = &ctx.accounts;
        let to_key = a.to.key();
        let bump = [ctx.bumps.exit_vault];
        let seeds: &[&[&[u8]]] = &[&[EXIT_SEED, to_key.as_ref(), &bump]];
        // whatever sat there before goes to `to` too, so it can close
        for (dest, amount) in [(a.relayer_tokens.to_account_info(), relay_fee), (a.to_tokens.to_account_info(), a.exit_tokens.amount - relay_fee)] {
            if amount > 0 {
                token::transfer_checked(
                    CpiContext::new_with_signer(
                        a.token_program.key(),
                        token::TransferChecked {
                            from: a.exit_tokens.to_account_info(),
                            mint: a.pair_mint.to_account_info(),
                            to: dest,
                            authority: a.exit_vault.to_account_info(),
                        },
                        seeds,
                    ),
                    amount,
                    a.pair_mint.decimals,
                )?;
            }
        }
        token::close_account(CpiContext::new_with_signer(
            a.token_program.key(),
            token::CloseAccount { account: a.exit_tokens.to_account_info(), destination: a.relayer.to_account_info(), authority: a.exit_vault.to_account_info() },
            seeds,
        ))
    }

    /// Devnet builds, upgrade authority only. Ends a coin for good: burns its token account's tokens, all lamports of
    /// curve, SOL vault and token account go to `to`. Mint + metadata stay. Refused while anything is staked.
    #[cfg(feature = "devnet")]
    pub fn close_curve(ctx: Context<CloseCurve>) -> Result<()> {
        let (stakes, paired) = Curve::try_deserialize(&mut &ctx.accounts.curve.try_borrow_data()?[..]).map_or((0, false), |c| (c.tail.rewards.stakes, c.paired()));
        require!(stakes == 0, CurveError::StakesOpen);
        // its pair vault would be left behind
        require!(!paired, CurveError::PairCoin);
        let a = &ctx.accounts;
        let mint_key = a.mint.key();
        let curve_bump = [ctx.bumps.curve];
        let curve_seeds: &[&[&[u8]]] = &[&[CURVE_SEED, mint_key.as_ref(), &curve_bump]];
        let before = a.to.lamports();
        let tokens = a.token_vault.amount;
        if tokens > 0 {
            token::burn(
                CpiContext::new_with_signer(
                    a.token_program.key(),
                    token::Burn { mint: a.mint.to_account_info(), from: a.token_vault.to_account_info(), authority: a.curve.to_account_info() },
                    curve_seeds,
                ),
                tokens,
            )?;
        }
        token::close_account(CpiContext::new_with_signer(
            a.token_program.key(),
            token::CloseAccount { account: a.token_vault.to_account_info(), destination: a.to.to_account_info(), authority: a.curve.to_account_info() },
            curve_seeds,
        ))?;
        let held = a.sol_vault.lamports();
        if held > 0 {
            let vault_bump = [ctx.bumps.sol_vault];
            system_program::transfer(
                CpiContext::new_with_signer(
                    a.system_program.key(),
                    system_program::Transfer { from: a.sol_vault.to_account_info(), to: a.to.to_account_info() },
                    &[&[SOL_SEED, mint_key.as_ref(), &vault_bump]],
                ),
                held,
            )?;
        }
        let curve = a.curve.to_account_info();
        let to = a.to.to_account_info();
        let paid = to.lamports().checked_add(curve.lamports()).ok_or(CurveError::Overflow)?;
        **to.try_borrow_mut_lamports()? = paid;
        **curve.try_borrow_mut_lamports()? = 0;
        curve.resize(0)?;
        curve.assign(&system_program::ID);
        emit!(CurveClosed { mint: mint_key, sol: paid - before, tokens });
        Ok(())
    }
}

/// Coin setup behind every create. `first_buy` = lamports of the creator's first buy (0 for a plain create), the
/// vault keeps them on top of its rent. A `pair` gives the curve its shape and boost.
#[allow(clippy::too_many_arguments)]
fn make_coin<'info>(
    a: &mut Create<'info>,
    bumps: &CreateBumps,
    payment_accounts: &[AccountInfo<'info>],
    name: String,
    symbol: String,
    uri: String,
    payment: &[u8],
    launch: Launch,
    first_buy: u64,
    pair: Option<&PairConfig>,
) -> Result<()> {
    require!(!name.is_empty() && name.len() <= NAME_MAX, CurveError::BadName);
    require!(!symbol.is_empty() && symbol.len() <= SYMBOL_MAX, CurveError::BadSymbol);
    require!(uri.len() <= URI_MAX, CurveError::BadUri);
    require!(launch.extra_ok(), CurveError::BadExtraFee);
    let (opening, payee, fee_bps) = (launch.opening, launch.payee, launch.fee_bps());
    require!(opening.allowed(fee_bps), CurveError::BadOpening);
    // the extra goes to the payee, w/o one it'd just be more platform fee
    require!(opening == Opening::default() || payee.kind != NO_REWARDS, CurveError::OpeningNeedsPayee);
    require!(payee.kind != CREATOR || payee.key != Pubkey::default(), CurveError::BadPayee);
    require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
    let mint_key = a.mint.key();

    let before = a.sol_vault.lamports();
    ring_call(&a.pool_program, payment_accounts, payment, None)?;
    let landed = a.sol_vault.lamports().checked_sub(before).ok_or(CurveError::BadPayment)?;
    // whatever the vault is short of rent, plus the first buy
    let vault_keeps = Rent::get()?.minimum_balance(0).saturating_sub(before).checked_add(first_buy).ok_or(CurveError::Overflow)?;
    require!(landed > 0 && landed >= vault_keeps, CurveError::BadPayment);
    if landed > vault_keeps {
        let vault_bump = [bumps.sol_vault];
        system_program::transfer(
            CpiContext::new_with_signer(
                a.system_program.key(),
                system_program::Transfer { from: a.sol_vault.to_account_info(), to: a.relayer.to_account_info() },
                &[&[SOL_SEED, mint_key.as_ref(), &vault_bump]],
            ),
            landed - vault_keeps,
        )?;
    }
    token::mint_to(
        CpiContext::new(
            a.token_program.key(),
            MintTo { mint: a.mint.to_account_info(), to: a.token_vault.to_account_info(), authority: a.relayer.to_account_info() },
        ),
        math::TOTAL_SUPPLY,
    )?;
    create_metadata(a, &name, &symbol, &uri)?;
    token::set_authority(
        CpiContext::new(
            a.token_program.key(),
            SetAuthority { current_authority: a.relayer.to_account_info(), account_or_mint: a.mint.to_account_info() },
        ),
        AuthorityType::MintTokens,
        None,
    )?;

    let now = Clock::get()?.unix_timestamp;
    let start = match pair {
        Some(p) => math::Reserves::starting(p.base, p.tokens_end, p.curve_tokens),
        None => math::Reserves::start(),
    };
    let c = &mut a.curve;
    c.mint = mint_key;
    c.base_sol = start.base_sol;
    c.tokens_end = start.tokens_end;
    c.curve_tokens = start.curve_tokens;
    c.sol_reserve = 0;
    c.tokens_for_sale = start.tokens_for_sale;
    c.pool_tokens = 0;
    c.bonded = false;
    c.fee_bps = fee_bps;
    c.fees_owed = 0;
    c.created_at = now;
    c.bonded_at = 0;
    c.trades = 0;
    c.bump = bumps.curve;
    c.vault_bump = bumps.sol_vault;
    c.tail = Tail { opening, rewards: Rewards::new(payee, now), pair: pair.map_or(Pair::default(), |p| Pair { mint: p.mint, boost: p.boost }) };
    emit!(CurveCreated { mint: mint_key, name, symbol, uri, fee_bps, time: now, market_cap: start.market_cap(math::TOTAL_SUPPLY) });
    if let Some(p) = pair {
        emit!(Paired { mint: mint_key, pair: p.mint });
    }
    if opening != Opening::default() {
        emit!(OpeningSet { mint: mint_key, fee_bps: opening.fee_bps, seconds: opening.seconds });
    }
    if payee.kind != NO_REWARDS {
        emit!(RewardsSet { mint: mint_key, kind: payee.kind, key: payee.key });
    }
    Ok(())
}

/// Opens the pool's SPL interface for a new mint (registry entry + vault), relayer pays.
fn open_pool_vault(a: &CreateAndBuy) -> Result<()> {
    let c = &a.create;
    let ix = Instruction {
        program_id: POOL_PROGRAM,
        accounts: vec![
            AccountMeta::new(c.relayer.key(), true),
            AccountMeta::new_readonly(a.protocol_config.key(), false),
            AccountMeta::new(a.asset_counter.key(), false),
            AccountMeta::new(a.registry.key(), false),
            AccountMeta::new_readonly(c.mint.key(), false),
            AccountMeta::new(a.pool_tokens.key(), false),
            AccountMeta::new_readonly(c.system_program.key(), false),
            AccountMeta::new_readonly(c.token_program.key(), false),
        ],
        data: vec![CREATE_SPL_INTERFACE],
    };
    invoke(
        &ix,
        &[
            c.relayer.to_account_info(),
            a.protocol_config.to_account_info(),
            a.asset_counter.to_account_info(),
            a.registry.to_account_info(),
            c.mint.to_account_info(),
            a.pool_tokens.to_account_info(),
            c.system_program.to_account_info(),
            c.token_program.to_account_info(),
            c.pool_program.to_account_info(),
        ],
    )?;
    Ok(())
}

/// Opens the coin's pair vault, ATA(curve, pair mint). The relayer pays, the creation's payment pays it back.
fn open_pair_vault<'info>(c: &Create<'info>, pair_mint: &Account<'info, Mint>, vault: &AccountInfo<'info>) -> Result<()> {
    anchor_spl::associated_token::create_idempotent(CpiContext::new(
        c.associated_token_program.key(),
        anchor_spl::associated_token::Create {
            payer: c.relayer.to_account_info(),
            associated_token: vault.clone(),
            authority: c.curve.to_account_info(),
            mint: pair_mint.to_account_info(),
            system_program: c.system_program.to_account_info(),
            token_program: c.token_program.to_account_info(),
        },
    ))
}

/// Pair coins' curve accounts hold the pair too. The relayer pays the extra rent like the rest of the creation.
fn grow_for_pair(c: &Create) -> Result<()> {
    let info = c.curve.to_account_info();
    let len = 8 + Curve::INIT_SPACE + Pair::INIT_SPACE;
    let short = Rent::get()?.minimum_balance(len).saturating_sub(info.lamports());
    if short > 0 {
        system_program::transfer(
            CpiContext::new(c.system_program.key(), system_program::Transfer { from: c.relayer.to_account_info(), to: info.clone() }),
            short,
        )?;
    }
    info.resize(len)?;
    Ok(())
}

/// No creator key = no signed terms. A signed payment is some create_and_buy's, its buy lamports would just go to
/// the relayer here.
fn no_terms(payment: &[u8]) -> Result<()> {
    let signed = payment.first() == Some(&RING_TRANSACT) && transfer_head(&mut Reader { data: payment, at: 1 })?.is_some();
    require!(!signed, CurveError::BadPayment);
    Ok(())
}

/// `amount` of the pair coin out of a coin's pair vault to `to`, the curve signs.
fn pair_pay<'info>(
    token_program: &AccountInfo<'info>,
    curve: &Account<'info, Curve>,
    pair_mint: &Account<'info, Mint>,
    vault: AccountInfo<'info>,
    to: AccountInfo<'info>,
    amount: u64,
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let mint = curve.mint;
    token::transfer_checked(
        CpiContext::new_with_signer(
            token_program.key(),
            token::TransferChecked { from: vault, mint: pair_mint.to_account_info(), to, authority: curve.to_account_info() },
            &[&[CURVE_SEED, mint.as_ref(), &[curve.bump]]],
        ),
        amount,
        pair_mint.decimals,
    )
}

/// What a pair swap goes through besides the route's own accounts. Only the route pda signs it and that pda owns
/// nothing but the wSOL account (open only inside the ix) and its pair account (empty between trades), so the
/// program can't touch more than the trade's input. What comes out gets measured where it lands.
struct Swap<'a, 'info> {
    program: &'a AccountInfo<'info>,
    route: &'a AccountInfo<'info>,
    route_bump: u8,
    wsol: &'a AccountInfo<'info>,
    wsol_bump: u8,
    native_mint: &'a AccountInfo<'info>,
    relayer: &'a AccountInfo<'info>,
    token_program: &'a AccountInfo<'info>,
    system: &'a AccountInfo<'info>,
}

impl<'info> Swap<'_, 'info> {
    /// Opens the wSOL account on the relayer's rent (back when it closes) plus `sol` out of `vault`. Lamports someone
    /// sent to the address before go to the relayer first, so it always holds exactly that.
    fn open_wsol(&self, vault: &AccountInfo<'info>, vault_seeds: &[&[u8]], sol: u64) -> Result<u64> {
        let bump = [self.wsol_bump];
        let seeds: &[&[&[u8]]] = &[&[WSOL_SEED, &bump]];
        let stray = self.wsol.lamports();
        if stray > 0 {
            system_program::transfer(
                CpiContext::new_with_signer(self.system.key(), system_program::Transfer { from: self.wsol.clone(), to: self.relayer.clone() }, seeds),
                stray,
            )?;
        }
        let rent = Rent::get()?.minimum_balance(TokenAccount::LEN);
        system_program::create_account(
            CpiContext::new_with_signer(self.system.key(), system_program::CreateAccount { from: self.relayer.clone(), to: self.wsol.clone() }, seeds),
            rent,
            TokenAccount::LEN as u64,
            &token::ID,
        )?;
        if sol > 0 {
            system_program::transfer(
                CpiContext::new_with_signer(self.system.key(), system_program::Transfer { from: vault.clone(), to: self.wsol.clone() }, &[vault_seeds]),
                sol,
            )?;
        }
        token::initialize_account3(CpiContext::new(
            self.token_program.key(),
            token::InitializeAccount3 { account: self.wsol.clone(), mint: self.native_mint.clone(), authority: self.route.clone() },
        ))?;
        Ok(rent)
    }

    fn close_wsol(&self, to: &AccountInfo<'info>) -> Result<()> {
        let bump = [self.route_bump];
        token::close_account(CpiContext::new_with_signer(
            self.token_program.key(),
            token::CloseAccount { account: self.wsol.clone(), destination: to.clone(), authority: self.route.clone() },
            &[&[ROUTE_SEED, &bump]],
        ))
    }

    /// CPIs the pair's program with the route's data, `amount` written in at `amount_at`.
    fn call(&self, r: &Route, accounts: &[AccountInfo<'info>], amount: u64) -> Result<()> {
        let at = r.amount_at as usize;
        let mut data = r.data.clone();
        data.get_mut(at..at + 8).ok_or(CurveError::BadRoute)?.copy_from_slice(&amount.to_le_bytes());
        let ix = Instruction {
            program_id: *self.program.key,
            accounts: accounts.iter().map(|a| AccountMeta { pubkey: *a.key, is_signer: a.key == self.route.key, is_writable: a.is_writable }).collect(),
            data,
        };
        let mut infos = accounts.to_vec();
        infos.push(self.program.clone());
        let bump = [self.route_bump];
        invoke_signed(&ix, &infos, &[&[ROUTE_SEED, &bump]])?;
        Ok(())
    }

    /// `sol` lamports out of the coin's `vault` (its seeds sign) into wSOL, all of it swapped into `pair_vault`.
    /// Returns what landed there.
    fn sol_in(&self, vault: &AccountInfo<'info>, vault_seeds: &[&[u8]], pair_vault: &AccountInfo<'info>, sol: u64, r: &Route, accounts: &[AccountInfo<'info>]) -> Result<u64> {
        let before = token_amount(pair_vault).ok_or(CurveError::BadRoute)?;
        self.open_wsol(vault, vault_seeds, sol)?;
        self.call(r, accounts, sol)?;
        require!(token_amount(self.wsol) == Some(0), CurveError::BadRoute);
        self.close_wsol(self.relayer)?;
        let got = token_amount(pair_vault).and_then(|now| now.checked_sub(before)).unwrap_or(0);
        require!(got > 0, CurveError::BadRoute);
        Ok(got)
    }
}

/// The payment's `ring_data_hash` has to be sha256(side tag || borsh(terms)). The spender's proof signs that hash,
/// so the relayer can't touch any of the terms (recipents, relay fee, first buy size, keys).
fn check_terms(side: &[u8], terms: impl AnchorSerialize, payment: &[u8]) -> Result<()> {
    let mut data = side.to_vec();
    terms.serialize(&mut data)?;
    let signed = transfer_head(&mut Reader { data: payment, at: 1 })?;
    require!(signed == Some(hash(&data).as_ref()), CurveError::TermsNotSigned);
    Ok(())
}

/// Payout record chain, each link is sha256(PAYOUT_LINK || borsh(record) || next), `next` all zeros after the last.
/// A payout reveals one record + the next hash, so only records chained at stake/refill time can get paid.
pub fn link(record: &RingRecipient, next: &[u8; 32]) -> Result<[u8; 32]> {
    let mut data = PAYOUT_LINK.to_vec();
    record.serialize(&mut data)?;
    data.extend_from_slice(next);
    Ok(hash(&data).to_bytes())
}

/// Lamports above rent, i.e. the refill float.
fn spare(stake: &AccountInfo) -> Result<u64> {
    Ok(stake.lamports().saturating_sub(Rent::get()?.minimum_balance(stake.data_len())))
}

fn vault_pay<'info>(system: &AccountInfo<'info>, vault: &AccountInfo<'info>, to: &AccountInfo<'info>, mint: &Pubkey, bump: u8, amount: u64) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    system_program::transfer(
        CpiContext::new_with_signer(*system.key, system_program::Transfer { from: vault.clone(), to: to.clone() }, &[&[SOL_SEED, mint.as_ref(), &[bump]]]),
        amount,
    )
}

/// Raw Metaplex CreateMetadataAccountV3 (tag 33): no creators/collection/uses, immutable. Relayer signs as mint
/// authority (still is at this point) and pays. Curve is named update authority, never used since it's immutable.
fn create_metadata(a: &Create, name: &str, symbol: &str, uri: &str) -> Result<()> {
    let mut data = Vec::with_capacity(20 + name.len() + symbol.len() + uri.len());
    data.push(33);
    for s in [name, symbol, uri] {
        data.extend_from_slice(&(s.len() as u32).to_le_bytes());
        data.extend_from_slice(s.as_bytes());
    }
    // seller fee 0, then creators/collection/uses None, is_mutable false, collection_details None
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&[0, 0, 0, 0, 0]);
    let ix = Instruction {
        program_id: METADATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(a.metadata.key(), false),
            AccountMeta::new_readonly(a.mint.key(), false),
            AccountMeta::new_readonly(a.relayer.key(), true),
            AccountMeta::new(a.relayer.key(), true),
            AccountMeta::new_readonly(a.curve.key(), false),
            AccountMeta::new_readonly(a.system_program.key(), false),
            AccountMeta::new_readonly(a.rent.key(), false),
        ],
        data,
    };
    invoke(
        &ix,
        &[
            a.metadata.to_account_info(),
            a.mint.to_account_info(),
            a.relayer.to_account_info(),
            a.curve.to_account_info(),
            a.system_program.to_account_info(),
            a.rent.to_account_info(),
            a.token_metadata_program.to_account_info(),
        ],
    )?;
    Ok(())
}

/// CPIs a ring transfer (`data`, `accounts` in pool order) signed by the ring config. The config may only sit in its
/// own slot so it never doubles as depositor or token authority, and nothing else of ours signs. Afterwards no token
/// acct may hold more than before except `into`: a transfer can carry public deposits and withdrawals, none of them
/// may move tokens in or out of the ring. Notes outside the ring are refused too, they could leave via the pool's ixs.
fn ring_call<'info>(pool: &AccountInfo<'info>, accounts: &[AccountInfo<'info>], data: &[u8], into: Option<Pubkey>) -> Result<()> {
    const SLOT: usize = 4;
    require!(data.first() == Some(&RING_TRANSACT), CurveError::BadRingCall);
    notes_stay_in_ring(data)?;
    require!(accounts.iter().enumerate().all(|(i, a)| (*a.key == RING_CONFIG) == (i == SLOT)), CurveError::BadRingCall);
    let ix = Instruction {
        program_id: POOL_PROGRAM,
        accounts: accounts
            .iter()
            .enumerate()
            .map(|(i, a)| AccountMeta { pubkey: *a.key, is_signer: a.is_signer || i == SLOT, is_writable: a.is_writable })
            .collect(),
        data: data.to_vec(),
    };
    let before: Vec<u64> = accounts.iter().map(|a| token_amount(a).unwrap_or(0)).collect();
    let mut infos = accounts.to_vec();
    infos.push(pool.clone());
    invoke_signed(&ix, &infos, &[&[RING_AUTH_SEED, &[RING_AUTH_BUMP]]])?;
    for (a, was) in accounts.iter().zip(before) {
        require!(token_amount(a).unwrap_or(0) <= was || Some(*a.key) == into, CurveError::TokensStayInRing);
    }
    Ok(())
}

/// Parses a ring transfer (pool `TransactIxData` after the tag) up to its outputs and returns its `ring_data_hash`.
/// The pool leaves that field's meaning to the ring and the spender's proof signs it.
fn transfer_head<'a>(r: &mut Reader<'a>) -> Result<Option<&'a [u8]>> {
    r.skip(8 + 33 + 16)?;
    for _ in 0..r.byte()? {
        match r.byte()? {
            0 | 1 => r.skip(8)?,
            2 | 3 => r.skip(9)?,
            _ => return err!(CurveError::BadRingCall),
        }
    }
    if r.option()? {
        r.skip(32)?;
    }
    Ok(if r.option()? { Some(r.take(32)?) } else { None })
}

/// Refuses outputs with confidential-encrypted data (encrypted encoding, scheme 3). A real note outside any ring has
/// to publish its owner and the pool only does that for those outputs, so every new note stays in our ring.
fn notes_stay_in_ring(data: &[u8]) -> Result<()> {
    let mut r = Reader { data, at: 1 };
    transfer_head(&mut r)?;
    for _ in 0..r.byte()? {
        r.skip(32)?;
        match r.byte()? {
            0 => r.skip(32)?,
            1 => r.skip(1)?,
            _ => return err!(CurveError::BadRingCall),
        }
        if r.option()? {
            let len = u16::from_le_bytes([r.byte()?, r.byte()?]) as usize;
            let out = r.take(len)?;
            let confidental = out.len() > 5
                && out[0] == 1
                && u32::from_le_bytes([out[1], out[2], out[3], out[4]]) as usize == out.len() - 5
                && out[5] == 3;
            require!(!confidental, CurveError::NoteOutsideRing);
        }
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).ok_or(CurveError::BadRingCall)?;
        let s = self.data.get(self.at..end).ok_or(CurveError::BadRingCall)?;
        self.at = end;
        Ok(s)
    }

    fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn option(&mut self) -> Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => err!(CurveError::BadRingCall),
        }
    }
}

/// Balance of a classic or t22 token account, None for anything else. Extended t22 accounts carry their type at
/// byte 165 (2 = token account).
fn token_amount(a: &AccountInfo) -> Option<u64> {
    let t22 = *a.owner == TOKEN_2022;
    if !t22 && *a.owner != token::ID {
        return None;
    }
    let d = a.try_borrow_data().ok()?;
    if d.len() != 165 && !(t22 && d.get(165) == Some(&2)) {
        return None;
    }
    Some(u64::from_le_bytes(d.get(64..72)?.try_into().ok()?))
}

// TODO: a few handlers build these by hand, could share TradeRing's sol_from/tokens_from
/// Where a ring deposit's funds come from: a curve's SOL vault or its token account (`bump` = the pool vault's).
enum Source<'info> {
    Sol {
        vault: AccountInfo<'info>,
        system: AccountInfo<'info>,
        pool_sol: AccountInfo<'info>,
    },
    Tokens {
        bump: u8,
        curve: AccountInfo<'info>,
        token_program: AccountInfo<'info>,
        mint: AccountInfo<'info>,
        vault: AccountInfo<'info>,
        pool_tokens: AccountInfo<'info>,
    },
}

/// Deposits `amount` into the ring for `to`. The source pda signs with `seeds`, the ring config with it's own.
fn ring_deposit<'info>(
    pool: &AccountInfo<'info>,
    tree: &AccountInfo<'info>,
    ring_config: &AccountInfo<'info>,
    from: Source<'info>,
    amount: u64,
    to: &RingRecipient,
    seeds: &[&[u8]],
) -> Result<()> {
    let chipertext_len = u16::try_from(to.ciphertext.len()).map_err(|_| CurveError::BadRecipient)?;
    let mut data = Vec::with_capacity(190 + to.ciphertext.len());
    data.extend_from_slice(&[RING_DEPOSIT, 1]);
    match &from {
        Source::Tokens { bump, .. } => data.extend_from_slice(&[1, *bump]),
        Source::Sol { .. } => data.push(0),
    }
    data.extend_from_slice(&[1, 0]);
    data.extend_from_slice(&to.view_tag);
    data.extend_from_slice(&to.owner_utxo_hash);
    data.extend_from_slice(&amount.to_le_bytes());
    data.extend_from_slice(&to.ring_data_hash);
    data.extend_from_slice(&to.tx_viewing_pk);
    data.extend_from_slice(&to.salt);
    data.extend_from_slice(&chipertext_len.to_le_bytes());
    data.extend_from_slice(&to.ciphertext);
    let ring = AccountMeta::new_readonly(RING_CONFIG, true);
    let (accounts, infos) = match from {
        Source::Tokens { curve, token_program, mint, vault, pool_tokens, .. } => (
            vec![
                AccountMeta::new(*tree.key, false),
                AccountMeta::new_readonly(*curve.key, true),
                ring,
                AccountMeta::new_readonly(POOL_PROGRAM, false),
                AccountMeta::new_readonly(*token_program.key, false),
                AccountMeta::new_readonly(*mint.key, false),
                AccountMeta::new(*vault.key, false),
                AccountMeta::new(*pool_tokens.key, false),
            ],
            vec![tree.clone(), curve, ring_config.clone(), pool.clone(), token_program, mint, vault, pool_tokens],
        ),
        Source::Sol { vault, system, pool_sol } => (
            vec![
                AccountMeta::new(*tree.key, false),
                AccountMeta::new(*vault.key, true),
                ring,
                AccountMeta::new_readonly(POOL_PROGRAM, false),
                AccountMeta::new_readonly(*system.key, false),
                AccountMeta::new(*pool_sol.key, false),
            ],
            vec![tree.clone(), vault, ring_config.clone(), pool.clone(), system, pool_sol],
        ),
    };
    invoke_signed(&Instruction { program_id: POOL_PROGRAM, accounts, data }, &infos, &[seeds, &[RING_AUTH_SEED, &[RING_AUTH_BUMP]]])?;
    Ok(())
}


fn math_error(e: MathError) -> Error {
    match e {
        MathError::Zero => CurveError::TooSmall.into(),
        MathError::TooMany => CurveError::TooMany.into(),
        MathError::Overflow => CurveError::Overflow.into(),
    }
}

/// remaining_accounts: the creator's ring transfer, in pool order.
#[derive(Accounts)]
pub struct Create<'info> {
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays for the new accounts + tx, the payment pays it back
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
    /// relayer is mint authority just for the one mint_to, dropped in the same ix
    #[account(init, payer = relayer, mint::decimals = math::DECIMALS, mint::authority = relayer, mint::token_program = token_program)]
    pub mint: Box<Account<'info, Mint>>,
    #[account(init, payer = relayer, space = 8 + Curve::INIT_SPACE, seeds = [CURVE_SEED, mint.key().as_ref()], bump)]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(init, payer = relayer, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: metadata pda (seeds checked), the metadata program creates it
    #[account(mut, seeds = [METADATA_SEED, METADATA_PROGRAM.as_ref(), mint.key().as_ref()], bump, seeds::program = METADATA_PROGRAM)]
    pub metadata: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    /// CHECK: address checked
    #[account(address = METADATA_PROGRAM)]
    pub token_metadata_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    pub rent: Sysvar<'info, Rent>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
}

/// `create`'s accounts + the pool's for the new mint vault and the first buy's deposit. remaining_accounts: the
/// creator's ring transfer, pool order.
#[derive(Accounts)]
pub struct CreateAndBuy<'info> {
    pub create: Create<'info>,
    /// CHECK: pool's protocol config, pool checks it
    pub protocol_config: UncheckedAccount<'info>,
    /// CHECK: pool's spl asset counter, pool checks it
    #[account(mut)]
    pub asset_counter: UncheckedAccount<'info>,
    /// CHECK: pool registry entry for the mint, the pool creates it here
    #[account(mut)]
    pub registry: UncheckedAccount<'info>,
    /// CHECK: pool vault for the mint, the pool creates it here
    #[account(mut)]
    pub pool_tokens: UncheckedAccount<'info>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SetRelayer<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    #[account(init_if_needed, payer = payer, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetRelayers<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    /// a config from before the list grows to full size here, set_relayer wants that size
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, realloc = 8 + Config::INIT_SPACE, realloc::payer = payer, realloc::zero = false)]
    pub config: Account<'info, Config>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitRing<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    /// CHECK: pool's protocol config, pool checks it
    pub protocol_config: UncheckedAccount<'info>,
    /// CHECK: address checked, the pool creates it and we sign as it
    #[account(mut, address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// remaining_accounts: the trader's ring transfer, pool order.
#[derive(Accounts)]
pub struct TradeRing<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: pool's vault for this mint, pool checks it
    #[account(mut)]
    pub pool_tokens: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets the relay fee
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

impl<'info> TradeRing<'info> {
    fn sol_from(&self) -> Source<'info> {
        Source::Sol { vault: self.sol_vault.to_account_info(), system: self.system_program.to_account_info(), pool_sol: self.pool_sol.to_account_info() }
    }

    fn tokens_from(&self, bump: u8) -> Source<'info> {
        Source::Tokens {
            bump,
            curve: self.curve.to_account_info(),
            token_program: self.token_program.to_account_info(),
            mint: self.mint.to_account_info(),
            vault: self.token_vault.to_account_info(),
            pool_tokens: self.pool_tokens.to_account_info(),
        }
    }

    /// Ring deposit out of this curve, the vault pda signs for SOL and the curve for tokens.
    fn deposit(&self, from: Source<'info>, amount: u64, to: &RingRecipient) -> Result<()> {
        let mint = self.mint.key();
        let (seed, bump) = match from {
            Source::Sol { .. } => (SOL_SEED, [self.curve.vault_bump]),
            Source::Tokens { .. } => (CURVE_SEED, [self.curve.bump]),
        };
        ring_deposit(&self.pool_program, &self.tree, &self.ring_config, from, amount, to, &[seed, mint.as_ref(), &bump])
    }

    fn pay_relayer(&self, amount: u64) -> Result<()> {
        vault_pay(&self.system_program, &self.sol_vault, &self.relayer, &self.mint.key(), self.curve.vault_bump, amount)
    }
}

/// TradeRing's accounts with the mint writable, it burns. remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct HandIn<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut)]
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: pool's vault for this mint, pool checks it
    #[account(mut)]
    pub pool_tokens: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets the relay fee
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

/// remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct Borrow<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// already funded by the holder through an exit, that covers the rent
    #[account(init, payer = relayer, space = 8 + Loan::INIT_SPACE, seeds = [LOAN_SEED, mint.key().as_ref(), key.key().as_ref()], bump)]
    pub loan: Box<Account<'info, Loan>>,
    /// the loan's key
    pub key: Signer<'info>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets the relay fee out of the loan pda
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

impl<'info> Borrow<'info> {
    /// Checks a borrow and runs its payment, returns the tokens it locked.
    fn lock(&mut self, relay_fee: u64, to: &RingRecipient, payment: &[u8], ring: &[AccountInfo<'info>]) -> Result<u64> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(self.curve.tail.rewards.kind == LOANS, CurveError::NoLoans);
        require!(relay_fee > 0 && relay_fee <= MAX_RELAY_FEE, CurveError::BadRelayFee);
        // the holder pays the pda's rent like for a stake, relay_fee > 0 is what makes this catch a short one
        let rent = Rent::get()?.minimum_balance(8 + Loan::INIT_SPACE);
        require!(self.loan.to_account_info().lamports() >= rent + relay_fee, CurveError::Unfunded);
        check_terms(BORROW_TERMS, (self.mint.key(), self.tree.key(), relay_fee, to, self.key.key()), payment)?;
        let sol_before = self.sol_vault.lamports();
        let tokens_before = self.token_vault.amount;
        ring_call(&self.pool_program, ring, payment, Some(self.token_vault.key()))?;
        require!(self.sol_vault.lamports() == sol_before, CurveError::BadPayment);
        self.token_vault.reload()?;
        let tokens = self.token_vault.amount.checked_sub(tokens_before).ok_or(CurveError::BadPayment)?;
        require!(tokens > 0, CurveError::BadPayment);
        Ok(tokens)
    }

    /// Writes the loan down once `amount` went out, the relay fee comes out of the loan pda.
    fn open(&mut self, tokens: u64, amount: u64, relay_fee: u64, bump: u8) -> Result<()> {
        self.loan.to_account_info().sub_lamports(relay_fee)?;
        self.relayer.add_lamports(relay_fee)?;
        let now = Clock::get()?.unix_timestamp;
        let (mint, key) = (self.mint.key(), self.key.key());
        let r = &mut self.curve.tail.rewards;
        r.held = r.held.checked_sub(amount).ok_or(CurveError::Overflow)?;
        r.paid = r.paid.checked_add(amount).ok_or(CurveError::Overflow)?;
        r.staked = r.staked.checked_add(tokens).ok_or(CurveError::Overflow)?;
        r.stakes = r.stakes.saturating_add(1);
        r.claims = r.claims.saturating_add(1);
        let (pot, lent, locked) = (r.held, r.paid, r.staked);
        self.loan.set_inner(Loan { mint, key, tokens, owed: amount, created_at: now, bump });
        emit!(Borrowed { mint, key, tokens, amount, fee: relay_fee, pot, lent, locked, time: now });
        Ok(())
    }
}

/// The loan's key signs, a relayer the config trusts sends it. remaining_accounts: the holder's ring transfer, pool
/// order.
#[derive(Accounts)]
pub struct Repay<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    #[account(mut, seeds = [LOAN_SEED, mint.key().as_ref(), key.key().as_ref()], bump = loan.bump)]
    pub loan: Box<Account<'info, Loan>>,
    /// the loan's key
    pub key: Signer<'info>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: pool's vault for this mint, pool checks it
    #[account(mut)]
    pub pool_tokens: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets the relay fee out of the loan's lamports
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

impl<'info> Repay<'info> {
    fn check(&self, relay_fee: u64, payment: &[u8]) -> Result<()> {
        require!(payment.first() == Some(&RING_TRANSACT), CurveError::BadPayment);
        require!(relay_fee <= MAX_RELAY_FEE, CurveError::BadRelayFee);
        check_terms(REPAY_TERMS, (self.mint.key(), self.loan.key), payment)
    }

    /// Ends the loan once its payment is in. The pda's lamports go through the SOL vault (a real transfer, same as
    /// unstake) and back into the ring next to the tokens.
    fn close(&mut self, tokens_to: &RingRecipient, sol_to: &RingRecipient, spl_bump: u8, relay_fee: u64) -> Result<()> {
        let (mint, key, tokens, owed, bump) = (self.mint.key(), self.loan.key, self.loan.tokens, self.loan.owed, self.loan.bump);
        let loan_info = self.loan.to_account_info();
        let lamports = loan_info.lamports();
        let back = lamports.checked_sub(relay_fee).ok_or(CurveError::BadRelayFee)?;
        loan_info.resize(0)?;
        loan_info.assign(&system_program::ID);
        system_program::transfer(
            CpiContext::new_with_signer(
                self.system_program.key(),
                system_program::Transfer { from: loan_info, to: self.sol_vault.to_account_info() },
                &[&[LOAN_SEED, mint.as_ref(), key.as_ref(), &[bump]]],
            ),
            lamports,
        )?;
        let tokens_before = self.token_vault.amount;
        let sol_before = self.sol_vault.lamports();
        let from = Source::Tokens {
            bump: spl_bump,
            curve: self.curve.to_account_info(),
            token_program: self.token_program.to_account_info(),
            mint: self.mint.to_account_info(),
            vault: self.token_vault.to_account_info(),
            pool_tokens: self.pool_tokens.to_account_info(),
        };
        ring_deposit(&self.pool_program, &self.tree, &self.ring_config, from, tokens, tokens_to, &[CURVE_SEED, mint.as_ref(), &[self.curve.bump]])?;
        if back > 0 {
            let from = Source::Sol { vault: self.sol_vault.to_account_info(), system: self.system_program.to_account_info(), pool_sol: self.pool_sol.to_account_info() };
            ring_deposit(&self.pool_program, &self.tree, &self.ring_config, from, back, sol_to, &[SOL_SEED, mint.as_ref(), &[self.curve.vault_bump]])?;
        }
        vault_pay(&self.system_program, &self.sol_vault, &self.relayer, &mint, self.curve.vault_bump, relay_fee)?;
        self.token_vault.reload()?;
        require!(
            Some(self.token_vault.amount) == tokens_before.checked_sub(tokens) && Some(self.sol_vault.lamports()) == sol_before.checked_sub(lamports),
            CurveError::BadPayment
        );
        let now = Clock::get()?.unix_timestamp;
        let r = &mut self.curve.tail.rewards;
        r.held = r.held.checked_add(owed).ok_or(CurveError::Overflow)?;
        r.paid = r.paid.checked_sub(owed).ok_or(CurveError::Overflow)?;
        r.staked = r.staked.checked_sub(tokens).ok_or(CurveError::Overflow)?;
        r.stakes = r.stakes.saturating_sub(1);
        let (pot, lent, locked) = (r.held, r.paid, r.staked);
        emit!(Repaid { mint, key, tokens, amount: owed, fee: relay_fee, back, pot, lent, locked, time: now });
        Ok(())
    }
}

/// remaining_accounts: `payment`'s accounts, pool order.
#[derive(Accounts)]
pub struct ExitRing<'info> {
    /// any signer, pays the tx and gets the relay fee
    #[account(mut)]
    pub relayer: Signer<'info>,
    /// CHECK: any wallet, the proof names its exit vault
    #[account(mut)]
    pub to: UncheckedAccount<'info>,
    /// pass-through, whatever lands here gets paid out in the same ix
    #[account(mut, seeds = [EXIT_SEED, to.key().as_ref()], bump)]
    pub exit_vault: SystemAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// No signer, the clock alone decides what a boost does.
#[derive(Accounts)]
pub struct BoostPool<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut)]
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

/// remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct StakeRing<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// already funded by the holder through an exit, that covers the rent
    #[account(init, payer = relayer, space = 8 + Stake::INIT_SPACE, seeds = [STAKE_SEED, mint.key().as_ref(), key.key().as_ref()], bump)]
    pub stake: Box<Account<'info, Stake>>,
    /// the stake's key
    pub key: Signer<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets the relay fee
    #[account(mut, constraint = config.trusts(&relayer.key()) @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

#[derive(Accounts)]
pub struct PayoutRing<'info> {
    #[account(mut, seeds = [CURVE_SEED, curve.mint.as_ref()], bump = curve.bump)]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut, seeds = [SOL_SEED, curve.mint.as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, seeds = [STAKE_SEED, curve.mint.as_ref(), stake.key.as_ref()], bump = stake.bump)]
    pub stake: Box<Account<'info, Stake>>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, gets `relay_fee` + any `fee_due`
    #[account(mut, address = config.relayer @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

#[derive(Accounts)]
pub struct Refill<'info> {
    #[account(mut, seeds = [STAKE_SEED, stake.mint.as_ref(), key.key().as_ref()], bump = stake.bump)]
    pub stake: Box<Account<'info, Stake>>,
    /// the stake's key
    pub key: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// pays the tx, the stake's float pays it back
    #[account(mut, address = config.relayer @ CurveError::NotRelayer)]
    pub relayer: Signer<'info>,
}

#[derive(Accounts)]
pub struct Unstake<'info> {
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump = curve.bump, has_one = mint)]
    pub curve: Box<Account<'info, Curve>>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    #[account(mut, seeds = [STAKE_SEED, mint.key().as_ref(), key.key().as_ref()], bump = stake.bump)]
    pub stake: Box<Account<'info, Stake>>,
    /// the stake's key
    pub key: Signer<'info>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: pool's vault for this mint, pool checks it
    #[account(mut)]
    pub pool_tokens: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// CHECK: has to be the config relayer, gets the stake's `fee_due` for the refills it sent
    #[account(mut, address = config.relayer @ CurveError::NotRelayer)]
    pub due_to: UncheckedAccount<'info>,
    /// any relayer, pays the tx and gets `relay_fee`
    #[account(mut)]
    pub relayer: Signer<'info>,
}

#[derive(Accounts)]
pub struct CreatorClaim<'info> {
    #[account(
        mut,
        seeds = [CURVE_SEED, curve.mint.as_ref()],
        bump = curve.bump,
        constraint = curve.tail.rewards.kind == CREATOR && curve.tail.rewards.key == key.key() @ CurveError::NotCreator,
    )]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut, seeds = [SOL_SEED, curve.mint.as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    /// the coin's creator rewards key
    pub key: Signer<'info>,
    /// CHECK: deposit tree, pool checks it
    #[account(mut)]
    pub tree: UncheckedAccount<'info>,
    /// CHECK: pool's SOL vault, pool checks it
    #[account(mut)]
    pub pool_sol: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = RING_CONFIG)]
    pub ring_config: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    /// any relayer, pays the tx and gets `relay_fee`
    #[account(mut)]
    pub relayer: Signer<'info>,
}

#[derive(Accounts)]
pub struct ClaimFees<'info> {
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    #[account(mut, seeds = [CURVE_SEED, curve.mint.as_ref()], bump = curve.bump)]
    pub curve: Box<Account<'info, Curve>>,
    #[account(mut, seeds = [SOL_SEED, curve.mint.as_ref()], bump = curve.vault_bump)]
    pub sol_vault: SystemAccount<'info>,
    /// CHECK: any address, authority's pick
    #[account(mut)]
    pub to: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetPair<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    pub mint: Box<Account<'info, Mint>>,
    #[account(init_if_needed, payer = payer, space = 8 + PairConfig::INIT_SPACE, seeds = [PAIR_SEED, mint.key().as_ref()], bump)]
    pub pair: Box<Account<'info, PairConfig>>,
    /// CHECK: pda, owns the route's accounts
    #[account(seeds = [ROUTE_SEED], bump)]
    pub route: UncheckedAccount<'info>,
    #[account(init_if_needed, payer = payer, associated_token::mint = mint, associated_token::authority = route, associated_token::token_program = token_program)]
    pub route_pair: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// `create`'s accounts + the pair and the coin's pair vault. remaining_accounts: the creator's ring transfer.
#[derive(Accounts)]
pub struct CreatePair<'info> {
    pub create: Create<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    /// CHECK: ATA(curve, pair mint), the ata program checks it when it opens it
    #[account(mut)]
    pub pair_vault: UncheckedAccount<'info>,
}

/// `create_and_buy`'s accounts + the pair, the coin's pair vault and the route. remaining_accounts: the creator's
/// ring transfer, then the route's.
#[derive(Accounts)]
pub struct CreateAndBuyPair<'info> {
    pub cb: CreateAndBuy<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = swap_program.key() == pair.swap_program @ CurveError::BadRoute)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    /// CHECK: ATA(curve, pair mint), the ata program checks it when it opens it
    #[account(mut)]
    pub pair_vault: UncheckedAccount<'info>,
    /// CHECK: pda, the swap's only signer
    #[account(seeds = [ROUTE_SEED], bump)]
    pub route: UncheckedAccount<'info>,
    /// CHECK: pda, a token account only inside the ix
    #[account(mut, seeds = [WSOL_SEED], bump)]
    pub wsol: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = native_mint::ID)]
    pub native_mint: UncheckedAccount<'info>,
    /// CHECK: the pair's swap program, checked against it above
    pub swap_program: UncheckedAccount<'info>,
}

/// TradeRing + the pair and the route. remaining_accounts: the trader's ring transfer (pool order), then the route's.
#[derive(Accounts)]
pub struct PairTrade<'info> {
    pub trade: TradeRing<'info>,
    #[account(
        seeds = [PAIR_SEED, pair_mint.key().as_ref()],
        bump = pair.bump,
        constraint = trade.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired,
        constraint = swap_program.key() == pair.swap_program @ CurveError::BadRoute,
    )]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = trade.curve, associated_token::token_program = trade.token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
    /// CHECK: pda, the swap's only signer
    #[account(seeds = [ROUTE_SEED], bump)]
    pub route: UncheckedAccount<'info>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = route, associated_token::token_program = trade.token_program)]
    pub route_pair: Box<Account<'info, TokenAccount>>,
    /// CHECK: pda, a token account only inside the ix
    #[account(mut, seeds = [WSOL_SEED], bump)]
    pub wsol: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = native_mint::ID)]
    pub native_mint: UncheckedAccount<'info>,
    /// CHECK: the pair's swap program, checked against it above
    pub swap_program: UncheckedAccount<'info>,
}

impl<'info> PairTrade<'info> {
    fn swap(&self, bumps: &PairTradeBumps) -> Swap<'_, 'info> {
        Swap {
            program: &self.swap_program,
            route: &self.route,
            route_bump: bumps.route,
            wsol: &self.wsol,
            wsol_bump: bumps.wsol,
            native_mint: &self.native_mint,
            relayer: &self.trade.relayer,
            token_program: &self.trade.token_program,
            system: &self.trade.system_program,
        }
    }

    /// Ring deposit of the pair coin out of the coin's pair vault, the curve signs.
    fn deposit_pair(&self, amount: u64, to: &RingRecipient) -> Result<()> {
        let t = &self.trade;
        let from = Source::Tokens {
            bump: self.pair.pool_bump,
            curve: t.curve.to_account_info(),
            token_program: t.token_program.to_account_info(),
            mint: self.pair_mint.to_account_info(),
            vault: self.pair_vault.to_account_info(),
            pool_tokens: self.pool_pair.to_account_info(),
        };
        t.deposit(from, amount, to)
    }

    /// `amount` of the pair coin out of the pair vault into the route's pair account, swapped into wSOL that lands in
    /// the SOL vault as SOL. The route has to spend exactly `amount`. Returns the lamports.
    fn sol_out(&self, bumps: &PairTradeBumps, amount: u64, r: &Route, accounts: &[AccountInfo<'info>]) -> Result<u64> {
        let t = &self.trade;
        let mint = t.mint.key();
        let held = self.route_pair.amount;
        pair_pay(&t.token_program, &t.curve, &self.pair_mint, self.pair_vault.to_account_info(), self.route_pair.to_account_info(), amount)?;
        let swap = self.swap(bumps);
        let vault_bump = [t.curve.vault_bump];
        let rent = swap.open_wsol(&t.sol_vault, &[SOL_SEED, mint.as_ref(), &vault_bump], 0)?;
        swap.call(r, accounts, amount)?;
        require!(token_amount(&self.route_pair.to_account_info()) == Some(held), CurveError::BadRoute);
        let sol = token_amount(&self.wsol).unwrap_or(0);
        require!(sol > 0, CurveError::BadRoute);
        let before = t.sol_vault.lamports();
        swap.close_wsol(&t.sol_vault)?;
        t.pay_relayer(rent)?;
        require!(Some(t.sol_vault.lamports()) == before.checked_add(sol), CurveError::BadRoute);
        Ok(sol)
    }
}

/// HandIn + the pair. remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct HandInPair<'info> {
    pub hand_in: HandIn<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = hand_in.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = hand_in.curve, associated_token::token_program = hand_in.token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
    /// gets the relay fee
    #[account(mut, token::mint = pair_mint, token::authority = hand_in.relayer)]
    pub relayer_pair: Box<Account<'info, TokenAccount>>,
}

/// Borrow + the pair. remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct BorrowPair<'info> {
    pub borrow: Borrow<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = borrow.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = borrow.curve, associated_token::token_program = borrow.token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
}

/// Repay + the pair. remaining_accounts: the holder's ring transfer, pool order.
#[derive(Accounts)]
pub struct RepayPair<'info> {
    pub repay: Repay<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = repay.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = repay.curve, associated_token::token_program = repay.token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
}

#[derive(Accounts)]
pub struct PayoutPair<'info> {
    pub payout: PayoutRing<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = payout.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = payout.curve, associated_token::token_program = token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
    /// gets the relay fee
    #[account(mut, token::mint = pair_mint, token::authority = payout.relayer)]
    pub relayer_pair: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct UnstakePair<'info> {
    pub unstake: Unstake<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = unstake.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = unstake.curve, associated_token::token_program = unstake.token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct CreatorClaimPair<'info> {
    pub claim: CreatorClaim<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump, constraint = claim.curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = claim.curve, associated_token::token_program = token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: pool's vault for the pair mint, pool checks it
    #[account(mut)]
    pub pool_pair: UncheckedAccount<'info>,
    /// gets the relay fee
    #[account(mut, token::mint = pair_mint, token::authority = claim.relayer)]
    pub relayer_pair: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct ClaimFeesPair<'info> {
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    #[account(mut, seeds = [CURVE_SEED, curve.mint.as_ref()], bump = curve.bump, constraint = curve.tail.pair.mint == pair_mint.key() @ CurveError::NotPaired)]
    pub curve: Box<Account<'info, Curve>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub pair_vault: Box<Account<'info, TokenAccount>>,
    /// any account of the pair mint, authority's pick
    #[account(mut, token::mint = pair_mint)]
    pub to: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
}

/// remaining_accounts: `payment`'s accounts, pool order.
#[derive(Accounts)]
pub struct ExitPair<'info> {
    /// any signer, pays the tx, gets the relay fee and the exit account's rent
    #[account(mut)]
    pub relayer: Signer<'info>,
    /// CHECK: any wallet, the proof names its exit vault's token account
    pub to: UncheckedAccount<'info>,
    /// CHECK: pda, signs for its token account
    #[account(seeds = [EXIT_SEED, to.key().as_ref()], bump)]
    pub exit_vault: UncheckedAccount<'info>,
    #[account(seeds = [PAIR_SEED, pair_mint.key().as_ref()], bump = pair.bump)]
    pub pair: Box<Account<'info, PairConfig>>,
    pub pair_mint: Box<Account<'info, Mint>>,
    /// pass-through: the sender opens it before this ix, it closes in it
    #[account(mut, associated_token::mint = pair_mint, associated_token::authority = exit_vault, associated_token::token_program = token_program)]
    pub exit_tokens: Box<Account<'info, TokenAccount>>,
    /// relayer_tokens itself when `to` is the relayer: a top-up from a Rings balance exits to it
    #[account(mut, dup, token::mint = pair_mint, token::authority = to)]
    pub to_tokens: Box<Account<'info, TokenAccount>>,
    #[account(mut, token::mint = pair_mint, token::authority = relayer)]
    pub relayer_tokens: Box<Account<'info, TokenAccount>>,
    /// CHECK: address checked
    #[account(address = POOL_PROGRAM)]
    pub pool_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

/// Curve is taken raw so curves in any old layout can be closed too.
#[cfg(feature = "devnet")]
#[derive(Accounts)]
pub struct CloseCurve<'info> {
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::RingsCurve>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ CurveError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    #[account(mut)]
    pub mint: Box<Account<'info, Mint>>,
    /// CHECK: seeds + owner checked, may be an old layout
    #[account(mut, seeds = [CURVE_SEED, mint.key().as_ref()], bump, owner = crate::ID)]
    pub curve: UncheckedAccount<'info>,
    #[account(mut, seeds = [SOL_SEED, mint.key().as_ref()], bump)]
    pub sol_vault: SystemAccount<'info>,
    #[account(mut, associated_token::mint = mint, associated_token::authority = curve, associated_token::token_program = token_program)]
    pub token_vault: Box<Account<'info, TokenAccount>>,
    /// CHECK: any address except the accounts being closed
    #[account(mut, constraint = ![curve.key(), sol_vault.key(), token_vault.key()].contains(&to.key()))]
    pub to: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub relayer: Pubkey,
    pub bump: u8,
    pub others: Relayers,
}

impl Config {
    pub fn trusts(&self, key: &Pubkey) -> bool {
        *key == self.relayer || self.others.0.contains(key)
    }
}

/// Relayers `set_relayers` lists next to ours. Configs from before the list end at `bump`, that reads as none.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Relayers(pub Vec<Pubkey>);

impl Space for Relayers {
    const INIT_SPACE: usize = 4 + 32 * MAX_RELAYERS;
}

impl AnchorSerialize for Relayers {
    fn serialize<W: Write>(&self, w: &mut W) -> IoResult<()> {
        self.0.serialize(w)
    }
}

impl AnchorDeserialize for Relayers {
    fn deserialize_reader<R: Read>(r: &mut R) -> IoResult<Relayers> {
        let mut first = [0u8; 1];
        if r.read(&mut first)? == 0 {
            return Ok(Relayers::default());
        }
        let keys = Vec::<Pubkey>::deserialize_reader(&mut (&first[..]).chain(&mut *r))?;
        if keys.len() > MAX_RELAYERS {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Relayers(keys))
    }
}

/// One per pair mint at ["pair", mint], the upgrade authority sets it. New coins copy the curve shape and boost, the
/// swap program and fee caps apply to every coin of the pair right away. Amounts in the pair coin's units.
#[account]
#[derive(InitSpace)]
pub struct PairConfig {
    pub mint: Pubkey,
    /// the only program pair trades swap through
    pub swap_program: Pubkey,
    /// bump of the pool's vault for the pair mint
    pub pool_bump: u8,
    pub base: u64,
    pub tokens_end: u64,
    pub curve_tokens: u64,
    pub boost: u64,
    /// relay fee caps on what gets paid in the pair coin: hand ins, creator claims, exits / payouts
    pub max_relay_fee: u64,
    pub max_payout_fee: u64,
    pub payout_min: u64,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Curve {
    pub mint: Pubkey,
    /// virtual SOL on the curve. Once bonded it counts what the boost spent (plus its `rest` after the last one)
    pub base_sol: u64,
    pub tokens_end: u64,
    pub curve_tokens: u64,
    pub sol_reserve: u64,
    pub tokens_for_sale: u64,
    /// 0 before bonding
    pub pool_tokens: u64,
    pub bonded: bool,
    pub fee_bps: u16,
    pub fees_owed: u64,
    pub created_at: i64,
    pub bonded_at: i64,
    pub trades: u64,
    pub bump: u8,
    pub vault_bump: u8,
    /// variable length, legacy curves end before it or right after the opening (see `Tail`)
    pub tail: Tail,
}

impl Curve {
    /// Reserves as a trade at `now` sees them, opening fee applied while still on the curve.
    pub fn trading(&self, now: i64) -> math::Reserves {
        if self.bonded {
            return self.reserves();
        }
        let age = now.saturating_sub(self.created_at).max(0) as u64;
        let o = self.tail.opening;
        math::Reserves { fee_bps: math::opening_fee(self.fee_bps, o.fee_bps, o.seconds, age), ..self.reserves() }
    }

    pub fn paired(&self) -> bool {
        self.tail.pair.mint != Pubkey::default()
    }

    /// what the boost spends, in the coin's own pair coin or SOL
    pub fn boost_total(&self) -> u64 {
        if self.paired() {
            return self.tail.pair.boost;
        }
        math::BOOST_SOL
    }

    /// Reserves as stored, at the coin's base fee with no opening applied. Quote trades with `trading(now)`.
    pub fn reserves(&self) -> math::Reserves {
        // legacy devnet coins kept BASE_SOL in base_sol after bonding, their pool never counted it
        let early = cfg!(feature = "devnet") && self.bonded && self.base_sol == math::BASE_SOL && !self.paired();
        math::Reserves {
            base_sol: if early { 0 } else { self.base_sol },
            tokens_end: self.tokens_end,
            curve_tokens: self.curve_tokens,
            sol_reserve: self.sol_reserve,
            tokens_for_sale: self.tokens_for_sale,
            pool_tokens: self.pool_tokens,
            bonded: self.bonded,
            fee_bps: self.fee_bps,
        }
    }

    /// Writes back what math's apply_* change. Not fee_bps: reserves from `trading` carry the opening fee, the coin
    /// keeps its base one.
    fn store(&mut self, r: &math::Reserves) {
        self.base_sol = r.base_sol;
        self.sol_reserve = r.sol_reserve;
        self.tokens_for_sale = r.tokens_for_sale;
        self.pool_tokens = r.pool_tokens;
        self.bonded = r.bonded;
    }
    #[allow(clippy::too_many_arguments)]
    /// Saves the reserves, splits the fee between rewards and platform, counts and emits the trade. The bonding one
    /// also stamps bonded_at and emits BondedEvent.
    fn record(&mut self, r: &math::Reserves, supply: u64, fee: u64, buy: bool, sol: u64, tokens: u64, relay_fee: u64, bonds: bool) -> Result<()> {
        let in_pool = self.bonded;
        self.store(r);
        let now = Clock::get()?.unix_timestamp;
        let reward = self.tail.rewards.collect(fee, r.fee_bps, now)?;
        self.fees_owed = self.fees_owed.checked_add(fee - reward).ok_or(CurveError::Overflow)?;
        self.trades = self.trades.saturating_add(1);
        emit!(TradeEvent {
            mint: self.mint,
            buy,
            pool: in_pool,
            sol,
            tokens,
            fee,
            relay_fee,
            sol_reserve: r.sol_reserve,
            tokens_for_sale: r.tokens_for_sale,
            pool_tokens: r.pool_tokens,
            market_cap: r.market_cap(supply),
            time: now,
            base_sol: r.base_sol,
            reward,
        });
        if bonds == true {
            self.bonded_at = now;
            emit!(BondedEvent { mint: self.mint, sol_reserve: r.sol_reserve, pool_tokens: r.pool_tokens, time: now });
        }
        Ok(())
    }
}

/// Stake pda at ["stake", mint, key]. `tokens` sit in the curve's token account and earn from `acc` on, `owed` is
/// earned but not paid yet, `fee_due` = refill fees it couldn't cover. `head` = hash of its remaining payout records.
/// Its lamports (rent + the refill float, which payouts top up to REFILL_SOL) are the holder's, back on unstake.
#[account]
#[derive(InitSpace)]
pub struct Stake {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub acc: u128,
    pub owed: u64,
    pub fee_due: u64,
    pub head: [u8; 32],
    pub payouts: u32,
    pub paid: u64,
    /// end of the clock hour of the last payout
    pub paid_window: i64,
    pub created_at: i64,
    pub bump: u8,
}

impl Stake {
    fn settle(&mut self, acc: u128) -> Result<()> {
        self.owed = self.owed.checked_add(math::earned(self.acc, acc, self.tokens)).ok_or(CurveError::Overflow)?;
        self.acc = acc;
        Ok(())
    }
}

/// Loan pda at ["loan", mint, key]. `tokens` sit locked in the curve's token account untill `owed` (lamports, or
/// the pair coin on pair coins) comes back, whenever that is. Its own lamports are the holder's, back on repay.
#[account]
#[derive(InitSpace)]
pub struct Loan {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub owed: u64,
    pub created_at: i64,
    pub bump: u8,
}

#[event]
pub struct RelayerSet {
    pub relayer: Pubkey,
}

#[event]
pub struct RelayersSet {
    pub relayers: Vec<Pubkey>,
}

#[event]
pub struct CurveCreated {
    pub mint: Pubkey,
    pub name: String,
    pub symbol: String,
    pub uri: String,
    pub fee_bps: u16,
    pub time: i64,
    /// starting mcap, lamports
    pub market_cap: u64,
}

/// Emitted next to CurveCreated when the coin has an opening fee.
#[event]
pub struct OpeningSet {
    pub mint: Pubkey,
    pub fee_bps: u16,
    pub seconds: u32,
}

/// Next to CurveCreated on coins with rewards. `key` is only set for CREATOR.
#[event]
pub struct RewardsSet {
    pub mint: Pubkey,
    pub kind: u8,
    pub key: Pubkey,
}

/// `sol`: what the buyer paid incl. fee, or what the seller got after it. Buys pay the relay fee on top, sells pay
/// it out of `sol`. `pool` = already bonded before this trade. `reward` = the part of `fee` that went to rewards.
#[event]
pub struct TradeEvent {
    pub mint: Pubkey,
    pub buy: bool,
    pub pool: bool,
    pub sol: u64,
    pub tokens: u64,
    pub fee: u64,
    pub relay_fee: u64,
    pub sol_reserve: u64,
    pub tokens_for_sale: u64,
    pub pool_tokens: u64,
    pub market_cap: u64,
    pub time: i64,
    pub base_sol: u64,
    pub reward: u64,
}

/// `staked` = coin's total staked after this one
#[event]
pub struct StakeEvent {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub staked: u64,
    pub time: i64,
}

/// `amount` went into the ring for record `index`, `fee` to the relayer.
#[event]
pub struct PayoutEvent {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub index: u32,
    pub amount: u64,
    pub fee: u64,
    pub time: i64,
}

#[event]
pub struct Refilled {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub fee: u64,
}

/// `tokens` and `amount` lamports back into the ring, `fee` = fee_due + relay_fee.
#[event]
pub struct UnstakeEvent {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub amount: u64,
    pub fee: u64,
    pub staked: u64,
    pub time: i64,
}

/// claim number `index`: `amount` into the ring, `fee` to the relayer
#[event]
pub struct CreatorClaimed {
    pub mint: Pubkey,
    pub index: u32,
    pub amount: u64,
    pub fee: u64,
    pub time: i64,
}

/// `tokens` burned for `sol` into the ring, `fee` to the relayer. `floor` and `supply` are what's left after it.
#[event]
pub struct HandedIn {
    pub mint: Pubkey,
    pub tokens: u64,
    pub sol: u64,
    pub fee: u64,
    pub floor: u64,
    pub supply: u64,
    pub time: i64,
}

/// `tokens` locked under `key`'s loan for `amount` into the ring (the pair coin on pair coins), `fee` in SOL to the
/// relayer. `pot`, `lent` and `locked` are the coin's after it.
#[event]
pub struct Borrowed {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub amount: u64,
    pub fee: u64,
    pub pot: u64,
    pub lent: u64,
    pub locked: u64,
    pub time: i64,
}

/// `amount` back into the pot, `tokens` unlocked into the ring and `back` (the loan's lamports less `fee`) with
/// them. The rest like Borrowed.
#[event]
pub struct Repaid {
    pub mint: Pubkey,
    pub key: Pubkey,
    pub tokens: u64,
    pub amount: u64,
    pub fee: u64,
    pub back: u64,
    pub pot: u64,
    pub lent: u64,
    pub locked: u64,
    pub time: i64,
}

/// `sol` spent buying `burned` tokens, `supply` is what's left. Only the last one moves `rest` to the platform fees.
#[event]
pub struct BoostEvent {
    pub mint: Pubkey,
    pub sol: u64,
    pub burned: u64,
    pub rest: u64,
    pub base_sol: u64,
    pub sol_reserve: u64,
    pub pool_tokens: u64,
    pub supply: u64,
    pub market_cap: u64,
    pub time: i64,
}

#[event]
pub struct BondedEvent {
    pub mint: Pubkey,
    pub sol_reserve: u64,
    pub pool_tokens: u64,
    pub time: i64,
}

#[event]
pub struct FeesClaimed {
    pub mint: Pubkey,
    pub amount: u64,
    pub to: Pubkey,
}

#[event]
pub struct PairSet {
    pub mint: Pubkey,
    pub swap_program: Pubkey,
    pub base: u64,
    pub tokens_end: u64,
    pub curve_tokens: u64,
    pub boost: u64,
}

/// Next to CurveCreated on pair coins. Their other events count in `pair`'s units, relay fees on trades stay SOL.
#[event]
pub struct Paired {
    pub mint: Pubkey,
    pub pair: Pubkey,
}

/// A pair trade's swap: `sol` lamports for `pair` of the pair coin, either way.
#[event]
pub struct Swapped {
    pub mint: Pubkey,
    pub buy: bool,
    pub sol: u64,
    pub pair: u64,
}

/// `sol` = lamports paid out to `to`, `tokens` = burned.
#[cfg(feature = "devnet")]
#[event]
pub struct CurveClosed {
    pub mint: Pubkey,
    pub sol: u64,
    pub tokens: u64,
}

#[error_code]
pub enum CurveError {
    #[msg("Name must be 1 to 32 bytes")]
    BadName,
    #[msg("Symbol must be 1 to 10 bytes")]
    BadSymbol,
    #[msg("Link must be at most 200 bytes")]
    BadUri,
    #[msg("Less out than the minimum asked")]
    Slippage,
    #[msg("Too small to trade")]
    TooSmall,
    #[msg("More tokens than the curve has sold")]
    TooMany,
    #[msg("Arithmetic overflow")]
    Overflow,
    #[msg("Nothing to claim")]
    NothingOwed,
    #[msg("Only the program's upgrade authority can do this")]
    NotUpgradeAuthority,
    #[msg("The payment must be one ring transfer into this curve's vault")]
    BadPayment,
    #[msg("Only a ring transfer, with the ring config in its own slot")]
    BadRingCall,
    #[msg("This buy bonds the curve and has SOL left over: it needs a refund recipient")]
    NoRefundRecipient,
    #[msg("Recipient ciphertext too long")]
    BadRecipient,
    #[msg("The relay fee is over the cap or not below the amount")]
    BadRelayFee,
    #[msg("Only a relayer the config names can send this")]
    NotRelayer,
    #[msg("Tokens can't leave the ring or come into it from a wallet")]
    TokensStayInRing,
    #[msg("A ring transfer can't make a note outside the ring")]
    NoteOutsideRing,
    #[msg("The payment doesn't sign where this trade pays out and its relay fee")]
    TermsNotSigned,
    #[msg("No boost is due")]
    NothingToBoost,
    #[msg("An opening fee must be over the coin's own fee and at most 99%, and take at most 24 hours to fall")]
    BadOpening,
    #[msg("A first buy can't fill the curve")]
    FirstBuyFills,
    #[msg("Rewards go to the holders or to a creator's key")]
    BadPayee,
    #[msg("This coin's rewards don't go to its holders")]
    NotForHolders,
    #[msg("Not the key this coin names for its creator's rewards")]
    NotCreator,
    #[msg("Not the stake's next payout record")]
    BadRecord,
    #[msg("This stake was paid this hour")]
    PaidThisHour,
    #[msg("Less earned than a payout sends")]
    TooLittle,
    #[msg("Tokens are staked or locked under a loan on this coin")]
    StakesOpen,
    #[msg("A stake opens on its holder's SOL, sent to its address first")]
    Unfunded,
    #[msg("The stake has nothing left to pay a refill with: a payout comes first")]
    EarnFirst,
    #[msg("Another program can't send an exit")]
    CalledByProgram,
    #[msg("This coin has no floor")]
    NoFloor,
    #[msg("Only a coin with rewards, a floor or loans can have an opening fee")]
    OpeningNeedsPayee,
    #[msg("An extra fee is 1, 2 or 3% and only on a coin whose fees go to a creator, its floor or its loans")]
    BadExtraFee,
    #[msg("This coin trades in its pair coin, use the pair instructions")]
    PairCoin,
    #[msg("This coin isn't paired with that mint")]
    NotPaired,
    #[msg("The swap has to go through the pair's program and spend exactly the trade's input")]
    BadRoute,
    #[msg("The swap gave less than the rate the payment signed")]
    BadRate,
    #[msg("A pair needs a curve that holds together and a boost under what it leaves in its pool")]
    BadPair,
    #[msg("The config lists 16 other relayers at most")]
    TooManyRelayers,
    #[msg("This coin has no loans")]
    NoLoans,
}

#[cfg(feature = "idl-build")]
mod idl;

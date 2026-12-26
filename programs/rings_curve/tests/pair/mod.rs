//! Pair coins (USDC). The curve runs in USDC, trades still pay and get paid in SOL, swapped through
//! tests/mock_swap (CPMM's swap_base_input) which the pair config names. Rewards, the floor, loans and platform fees
//! stay in USDC.
use super::*;
use rings_curve::instruction::SetPair as PairArgs;
use rings_curve::{
    CreatorClaimed, CurveCreated, FeesClaimed, Pair, PairConfig, PairSet, Paired, Route, Swapped, BUY_PAIR_TERMS, CREATE_BUY_PAIR_TERMS,
    CREATE_PAIR_TERMS, PAIR_SEED, RATE_ONE, ROUTE_SEED, SELL_PAIR_TERMS, WSOL_SEED,
};
use spl_token::native_mint;

/// test USDC, 6 decimals like the real one
const USDC: Pubkey = Pubkey::new_from_array([0x0c; 32]);
/// a dollar at the build's scale, devnet's USDC curves are 1/100 like its SOL ones
const USD: u64 = 1_000_000 / math::SOL_SCALE;
/// the USDC shape: y0 = 34/29 of supply, rounded so the $5K base comes out whole. pair_shape works out the rest
const PAIR_Y0: u64 = 1_172_413_793_200_000;
const PAIR_BASE: u64 = 5_862_068_966;
const PAIR_BOOST: u64 = 2_100 * USD;
/// caps on relay fees paid in USDC
const PAIR_RELAY_CAP: u64 = 200_000;
const PAIR_PAYOUT_CAP: u64 = 20_000;
const PAIR_PAYOUT_MIN: u64 = 100_000;
/// mock swap's SOL/USDC pool: 128.80 USDC a SOL, 0.25%
const POOL_SOL: u64 = 1_000_000 * SOL;
const POOL_USDC: u64 = POOL_SOL / 10_000 * 1_288;
const SWAP_FEE_BPS: u16 = 25;
/// USDC in the ring from the start, for the exits
const RING_USDC: u64 = 50_000 * USD;
const SWAP_POOL: Pubkey = Pubkey::new_from_array([0x5b; 32]);
const AMM_CONFIG: Pubkey = Pubkey::new_from_array([0x5c; 32]);
const OBSERVATION: Pubkey = Pubkey::new_from_array([0x5d; 32]);
const SWAP_BASE_INPUT: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
/// mock swap modes
const HONEST: u8 = 0;
const HALF_IN: u8 = 1;
const HALF_OUT: u8 = 2;
const NOTHING_OUT: u8 = 3;
/// PairTrade's own accounts, the payment's come after
const PAY_PAIR: usize = PAY + 9;
const COMPUTE_BUDGET: Pubkey = pubkey!("ComputeBudget111111111111111111111111111111");

/// (base, tokens_end, curve_tokens) at this build's scale. tokens_end = smallest y with y^2 >= y0^2 * 5/34, the
/// price goes 6.8x by there
fn pair_shape() -> (u64, u64, u64) {
    let target = PAIR_Y0 as u128 * PAIR_Y0 as u128 * 5 / 34;
    let mut y = (target as f64).sqrt() as u128;
    while y * y < target {
        y += 1;
    }
    while (y - 1) * (y - 1) >= target {
        y -= 1;
    }
    (PAIR_BASE.div_ceil(math::SOL_SCALE), y as u64, PAIR_Y0 - y as u64)
}
fn usdc_pair() -> PairArgs {
    let (base, tokens_end, curve_tokens) = pair_shape();
    let pool_bump = Pubkey::find_program_address(&[b"vault", USDC.as_ref()], &POOL_PROGRAM).1;
    PairArgs {
        swap_program: SWAP,
        pool_bump,
        base,
        tokens_end,
        curve_tokens,
        boost: PAIR_BOOST,
        max_relay_fee: PAIR_RELAY_CAP,
        max_payout_fee: PAIR_PAYOUT_CAP,
        payout_min: PAIR_PAYOUT_MIN,
    }
}
fn pair_config_of(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[PAIR_SEED, mint.as_ref()], &rings_curve::ID).0
}
fn route_pda() -> Pubkey {
    Pubkey::find_program_address(&[ROUTE_SEED], &rings_curve::ID).0
}
fn wsol() -> Pubkey {
    Pubkey::find_program_address(&[WSOL_SEED], &rings_curve::ID).0
}
fn pair_vault_of(mint: &Pubkey) -> Pubkey {
    ata(&curve_of(mint), &USDC)
}
/// the mock swap pool's vault for `mint`
pub(super) fn swap_vault(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"vault", mint.as_ref()], &SWAP).0
}
fn swap_auth() -> Pubkey {
    Pubkey::find_program_address(&[b"auth"], &SWAP).0
}
/// out per RATE_ONE in, rounded down so `rate(out, input)` always passes for that swap
fn rate(out: u64, input: u64) -> u64 {
    (out as u128 * RATE_ONE as u128 / input as u128) as u64
}
/// hash a pair trade's payment signs: the SOL trade's terms + the swap's min rate
fn pair_terms(side: &[u8], mint: &Pubkey, tree: &Pubkey, relay_fee: u64, to: &RingRecipient, refund: Option<&RingRecipient>, min_rate: u64) -> [u8; 32] {
    let refund = refund.map_or(vec![0], |r| [vec![1], recipient_bytes(r)].concat());
    let t = [side, mint.as_ref(), tree.as_ref(), &relay_fee.to_le_bytes(), &recipient_bytes(to), &refund, &min_rate.to_le_bytes()].concat();
    solana_sha256_hasher::hash(&t).to_bytes()
}
/// CPMM's swap_base_input on the mock's pool for coin `mint`: blank amount (the program writes it in at 8), no
/// minimum out, CPMM's account order. SOL in spends the route's wSOL into the coin's pair vault, USDC in spends
/// the route's own USDC account into its wSOL
fn swap_route(mint: &Pubkey, sol_in: bool, min_rate: u64) -> (Route, Vec<AccountMeta>) {
    let mut data = SWAP_BASE_INPUT.to_vec();
    data.extend_from_slice(&[0; 16]);
    let (sol, usdc) = (native_mint::ID, USDC);
    let (input, output, from, into) = if sol_in { (wsol(), pair_vault_of(mint), sol, usdc) } else { (ata(&route_pda(), &USDC), wsol(), usdc, sol) };
    let accounts = vec![
        AccountMeta::new_readonly(route_pda(), false),
        AccountMeta::new_readonly(swap_auth(), false),
        AccountMeta::new_readonly(AMM_CONFIG, false),
        AccountMeta::new(SWAP_POOL, false),
        AccountMeta::new(input, false),
        AccountMeta::new(output, false),
        AccountMeta::new(swap_vault(&from), false),
        AccountMeta::new(swap_vault(&into), false),
        AccountMeta::new_readonly(SPL_TOKEN, false),
        AccountMeta::new_readonly(SPL_TOKEN, false),
        AccountMeta::new_readonly(from, false),
        AccountMeta::new_readonly(into, false),
        AccountMeta::new(OBSERVATION, false),
    ];
    (Route { data, amount_at: 8, accounts: 13, min_rate }, accounts)
}
fn budget(units: u32) -> Instruction {
    Instruction::new_with_bytes(COMPUTE_BUDGET, &[&[2u8][..], &units.to_le_bytes()].concat(), vec![])
}
/// `ix` sent through tests/caller
fn through(ix: &Instruction) -> Instruction {
    let accounts = [vec![AccountMeta::new_readonly(ix.program_id, false)], ix.accounts.clone()].concat();
    Instruction::new_with_bytes(CALLER, &ix.data, accounts)
}

impl Env {
    /// Env::new + USDC paired on the mock swap, then a pair coin with `launch` as the current coin
    fn paired(launch: Launch) -> Env {
        let mut e = Env::new();
        e.open_usdc();
        let a = e.authority.insecure_clone();
        e.ok(&[e.set_pair_ix(&a.pubkey(), &USDC, usdc_pair())], &[&a]);
        e.mint = e.create_pair_launch(launch).0;
        e.check_books();
        e
    }
    /// test USDC + the native mint, the ring's USDC (RING_USDC), the relayer's USDC account and the mock swap's pool
    fn open_usdc(&mut self) {
        self.mint_at(native_mint::ID, 9, 0);
        self.mint_at(USDC, 6, RING_USDC + POOL_USDC);
        self.token_account_at(ring_tokens(&USDC), &ring_auth(), &USDC, RING_USDC);
        let relayer = self.relayer.pubkey();
        let relayer_usdc = self.token_account(&relayer, &USDC, 0);
        self.token_account_at(swap_vault(&USDC), &swap_auth(), &USDC, POOL_USDC);
        self.token_account_at(swap_vault(&native_mint::ID), &swap_auth(), &native_mint::ID, POOL_SOL);
        let lamports = self.svm.minimum_balance_for_rent_exemption(3);
        let data = [&[HONEST][..], &SWAP_FEE_BPS.to_le_bytes()].concat();
        self.svm.set_account(SWAP_POOL, Account { lamports, data, owner: SWAP, executable: false, rent_epoch: 0 }).unwrap();
        self.swap_sol = self.lamports(&swap_vault(&native_mint::ID));
        self.usdc_accounts.extend([ring_tokens(&USDC), relayer_usdc, swap_vault(&USDC), ata(&route_pda(), &USDC)]);
    }
    /// fake mint, no authorities
    fn mint_at(&mut self, adress: Pubkey, decimals: u8, supply: u64) {
        let mut data = vec![0u8; 82];
        data[36..44].copy_from_slice(&supply.to_le_bytes());
        data[44] = decimals;
        data[45] = 1;
        let lamports = self.svm.minimum_balance_for_rent_exemption(82);
        self.svm.set_account(adress, Account { lamports, data, owner: SPL_TOKEN, executable: false, rent_epoch: 0 }).unwrap();
    }
    fn swap_mode(&mut self, mode: u8) {
        let mut pool = self.svm.get_account(&SWAP_POOL).unwrap();
        pool.data[0] = mode;
        self.svm.set_account(SWAP_POOL, pool).unwrap();
    }
    /// what the mock swap gives for `amount` in right now, same math
    fn quote(&self, amount: u64, sol_in: bool) -> u64 {
        let (sol, usdc) = (self.tokens(&swap_vault(&native_mint::ID)), self.tokens(&swap_vault(&USDC)));
        let (x, y) = if sol_in { (sol, usdc) } else { (usdc, sol) };
        let net = amount as u128 - (amount as u128 * SWAP_FEE_BPS as u128).div_ceil(10_000);
        (net * y as u128 / (x as u128 + net)) as u64
    }
    /// USDC balance, 0 for accounts that aren't there (closed exits)
    fn usdc(&self, k: &Pubkey) -> u64 {
        self.svm.get_account(k).filter(|a| a.data.len() == 165).map_or(0, |a| u64::from_le_bytes(a.data[64..72].try_into().unwrap()))
    }
    /// USDC only ever moves: whatever can hold it adds up to the supply. The route's account is empty between
    /// trades and the wSOL one gone
    pub(crate) fn check_usdc(&self) {
        let total: u64 = self.usdc_accounts.iter().map(|k| self.usdc(k)).sum();
        assert_eq!(total, RING_USDC + POOL_USDC);
        assert_eq!(self.usdc(&ata(&route_pda(), &USDC)), 0);
        assert!(self.svm.get_account(&wsol()).is_none_or(|a| a.lamports == 0));
    }
    fn pair_config(&self) -> PairConfig {
        PairConfig::try_deserialize(&mut self.svm.get_account(&pair_config_of(&USDC)).unwrap().data.as_slice()).unwrap()
    }
    fn set_pair_ix(&self, authority: &Pubkey, mint: &Pubkey, args: PairArgs) -> Instruction {
        let metas = rings_curve::accounts::SetPair {
            payer: *authority,
            authority: *authority,
            program: rings_curve::ID,
            program_data: programdata(),
            mint: *mint,
            pair: pair_config_of(mint),
            route: route_pda(),
            route_pair: ata(&route_pda(), mint),
            token_program: SPL_TOKEN,
            associated_token_program: ATA_PROGRAM,
            system_program: Pubkey::default(),
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &args.data(), metas)
    }

    // creating

    /// a SOL coin's creation_cost + the pair vault and the curve's 40 extra bytes
    fn pair_creation_cost(&self) -> u64 {
        let rent = |n| self.svm.minimum_balance_for_rent_exemption(n);
        self.creation_cost() + rent(165) + rent(8 + Curve::INIT_SPACE + Pair::INIT_SPACE) - rent(8 + Curve::INIT_SPACE)
    }
    fn create_pair_ix(&self, mint: &Pubkey, p: Payment, launch: Launch) -> Instruction {
        let mut metas =
            rings_curve::accounts::CreatePair { create: self.create_accounts(mint), pair: pair_config_of(&USDC), pair_mint: USDC, pair_vault: pair_vault_of(mint) }
                .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::CreatePair { name: "Paired".into(), symbol: "PAIR".into(), uri: String::new(), payment: p.data, launch }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// pair coin paid out of ring SOL, the relayer breaks even. A creator key gets signed with the pair mint
    fn create_pair_launch(&mut self, launch: Launch) -> (Pubkey, TransactionMetadata) {
        let mint = Keypair::new_from_array([0x60 + self.mints.len() as u8; 32]);
        let mut p = self.sol_payment_to(self.pair_creation_cost() + self.vault_rent(), vault_of(&mint.pubkey()));
        if launch.payee.kind == CREATOR {
            p = p.signing(solana_sha256_hasher::hash(&[CREATE_PAIR_TERMS, mint.pubkey().as_ref(), USDC.as_ref(), launch.payee.key.as_ref()].concat()).to_bytes());
        }
        let ixs = [self.create_pair_ix(&mint.pubkey(), p, launch), self.open_ring_tokens_ix(&mint.pubkey())];
        let r = self.relayer.insecure_clone();
        let before = self.lamports(&r.pubkey());
        let m = self.ok(&ixs, &[&r, &mint]);
        assert_eq!(self.lamports(&r.pubkey()), before, "the relayer breaks even");
        self.book_pair_coin(mint.pubkey());
        (mint.pubkey(), m)
    }
    fn book_pair_coin(&mut self, mint: Pubkey) {
        self.out += self.pair_creation_cost();
        self.mints.push(mint);
        self.usdc_accounts.push(pair_vault_of(&mint));
    }
    /// create_and_buy_pair for `mint` with a first buy of `buy` lamports for `to`, the payment signing `min_rate`
    /// (and the creator key if any). Goes with a compute budget, it does a lot
    fn create_and_buy_pair_ixs(&self, mint: &Pubkey, buy: u64, to: &RingRecipient, launch: Launch, min_rate: u64) -> Vec<Instruction> {
        let p = self.sol_payment_to(self.pair_creation_cost() + self.vault_rent() + buy, vault_of(mint));
        let t = [CREATE_BUY_PAIR_TERMS, mint.as_ref(), self.tree.as_ref(), &buy.to_le_bytes(), &recipient_bytes(to), &min_rate.to_le_bytes()].concat();
        let t = if launch.payee.kind == CREATOR { [t, launch.payee.key.to_bytes().to_vec()].concat() } else { t };
        let p = p.signing(solana_sha256_hasher::hash(&t).to_bytes());
        let (route, swap) = swap_route(mint, true, min_rate);
        let mut metas = rings_curve::accounts::CreateAndBuyPair {
            cb: rings_curve::accounts::CreateAndBuy {
                create: self.create_accounts(mint),
                protocol_config: PROTOCOL_CONFIG,
                asset_counter: asset_counter(),
                registry: registry_of(mint),
                pool_tokens: ring_tokens(mint),
                tree: self.tree,
                ring_config: RING_CONFIG,
            },
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(mint),
            route: route_pda(),
            wsol: wsol(),
            native_mint: native_mint::ID,
            swap_program: SWAP,
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        metas.extend(swap);
        let data = rings_curve::instruction::CreateAndBuyPair {
            name: "First".into(),
            symbol: "FIRST".into(),
            uri: String::new(),
            buy,
            to: to.clone(),
            spl_bump: 255,
            route,
            payment: p.data,
            launch,
        }
        .data();
        vec![budget(400_000), Instruction::new_with_bytes(rings_curve::ID, &data, metas)]
    }

    // trading

    fn pair_trade_ix(&self, data: Vec<u8>, payment: Vec<AccountMeta>, swap: Vec<AccountMeta>) -> Instruction {
        let mut metas = rings_curve::accounts::PairTrade {
            trade: self.trade_accounts(),
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
            route: route_pda(),
            route_pair: ata(&route_pda(), &USDC),
            wsol: wsol(),
            native_mint: native_mint::ID,
            swap_program: SWAP,
        }
        .to_account_metas(None);
        metas.extend(payment);
        metas.extend(swap);
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    fn buy_pair_as_is(&self, p: Payment, min_tokens_out: u64, to: RingRecipient, refund: Option<RingRecipient>, route: Route, swap: Vec<AccountMeta>) -> Instruction {
        let data = rings_curve::instruction::BuyPair { min_tokens_out, to, refund, spl_bump: 255, relay_fee: self.relay_fee, route, payment: p.data }.data();
        self.pair_trade_ix(data, p.accounts, swap)
    }
    fn sell_pair_as_is(&self, p: Payment, min_sol_out: u64, to: RingRecipient, route: Route, swap: Vec<AccountMeta>) -> Instruction {
        let data = rings_curve::instruction::SellPair { min_sol_out, to, relay_fee: self.relay_fee, route, payment: p.data }.data();
        self.pair_trade_ix(data, p.accounts, swap)
    }
    /// buy_pair paying `lamports` of ring SOL, signed over its terms and `min_rate`
    fn buy_pair_ix(&self, lamports: u64, min_tokens_out: u64, to: RingRecipient, refund: Option<RingRecipient>, min_rate: u64) -> Instruction {
        let hash = pair_terms(BUY_PAIR_TERMS, &self.mint, &self.tree, self.relay_fee, &to, refund.as_ref(), min_rate);
        let (route, swap) = swap_route(&self.mint, true, min_rate);
        self.buy_pair_as_is(self.sol_payment(lamports).signing(hash), min_tokens_out, to, refund, route, swap)
    }
    fn sell_pair_ix(&self, tokens: u64, min_sol_out: u64, to: RingRecipient, min_rate: u64) -> Instruction {
        let hash = pair_terms(SELL_PAIR_TERMS, &self.mint, &self.tree, self.relay_fee, &to, None, min_rate);
        let (route, swap) = swap_route(&self.mint, false, min_rate);
        self.sell_pair_as_is(self.token_payment(tokens).signing(hash), min_sol_out, to, route, swap)
    }
    /// buys with `lamports` of ring SOL for recipient(1), what a bonding buy leaves of the USDC back in for
    /// recipient(2). Swap, curve and balances checked against the mock's and math's numbers. Returns the tokens
    fn buy_pair_paying(&mut self, lamports: u64) -> u64 {
        let c = self.curve();
        let r = c.trading(self.now());
        let spend = lamports - self.relay_fee;
        let got = self.quote(spend, true);
        let q = math::buy(&r, got).unwrap();
        let relayer = self.relayer.pubkey();
        let (vault, relayer_before) = (self.usdc(&pair_vault_of(&self.mint)), self.lamports(&relayer));
        let m = self.relay_ok(self.buy_pair_ix(lamports, q.tokens_out, recipient(1), Some(recipient(2)), rate(got, spend)));
        let mut paid = vec![(q.tokens_out, owner(1))];
        if got > q.sol_in {
            paid.push((got - q.sol_in, owner(2)));
        }
        assert_eq!(deposits(&m), paid);
        assert_eq!(events(&m)[0], Swapped { mint: self.mint, buy: true, sol: spend, pair: got }.data());
        self.paid_fee(&c, q.fee, r.fee_bps, &m);
        assert_eq!(self.curve().sol_reserve, c.sol_reserve + q.net);
        assert_eq!(self.usdc(&pair_vault_of(&self.mint)), vault + q.sol_in);
        // the wSOL account's rent comes back
        assert_eq!(self.lamports(&relayer), relayer_before + self.relay_fee - SIG_FEE);
        self.out += self.relay_fee;
        self.check_books();
        q.tokens_out
    }
    /// sells `tokens` for recipient(3), the USDC they fetch swapped into SOL. Returns the SOL that went in
    fn sell_pair_paying(&mut self, tokens: u64) -> u64 {
        let c = self.curve();
        let r = c.trading(self.now());
        let s = math::sell(&r, tokens).unwrap();
        let sol = self.quote(s.sol_out, false);
        let out = sol - self.relay_fee;
        let relayer = self.relayer.pubkey();
        let (vault, relayer_before) = (self.usdc(&pair_vault_of(&self.mint)), self.lamports(&relayer));
        let m = self.relay_ok(self.sell_pair_ix(tokens, out, recipient(3), rate(sol, s.sol_out)));
        assert_eq!(deposits(&m), vec![(out, owner(3))]);
        assert_eq!(events(&m)[0], Swapped { mint: self.mint, buy: false, sol, pair: s.sol_out }.data());
        self.paid_fee(&c, s.fee, r.fee_bps, &m);
        assert_eq!(self.curve().sol_reserve, c.sol_reserve - s.gross);
        assert_eq!(self.usdc(&pair_vault_of(&self.mint)), vault - s.sol_out);
        assert_eq!(self.lamports(&relayer), relayer_before + self.relay_fee - SIG_FEE);
        self.out += self.relay_fee;
        self.check_books();
        out
    }

    // floor, stakes, claims, exits

    fn hand_in_pair_ix(&self, tokens: u64, min_out: u64, to: RingRecipient) -> Instruction {
        let p = self.token_payment(tokens).signing(terms(HAND_IN_TERMS, &self.mint, &self.tree, self.relay_fee, &to, None));
        let mut metas = rings_curve::accounts::HandInPair {
            hand_in: rings_curve::accounts::HandIn {
                curve: curve_of(&self.mint),
                mint: self.mint,
                sol_vault: vault_of(&self.mint),
                token_vault: token_vault_of(&self.mint),
                tree: self.tree,
                pool_sol: self.pool_sol,
                pool_tokens: ring_tokens(&self.mint),
                ring_config: RING_CONFIG,
                pool_program: POOL_PROGRAM,
                token_program: SPL_TOKEN,
                system_program: Pubkey::default(),
                config: config(),
                relayer: self.relayer.pubkey(),
            },
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
            relayer_pair: ata(&self.relayer.pubkey(), &USDC),
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::HandInPair { min_out, to, relay_fee: self.relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// hands `tokens` in for recipient(5): USDC out of the floor alone, the relay fee in USDC too. Returns what
    /// went into the ring
    fn hand_in_pair_ok(&mut self, tokens: u64) -> u64 {
        let (c, supply, ring) = (self.curve(), self.mint_account().supply, self.ring_tokens());
        let amount = math::hand_in(c.tail.rewards.held, supply, tokens).unwrap();
        let out = amount - self.relay_fee;
        let r = self.relayer.pubkey();
        let (fees, sol) = (self.usdc(&ata(&r, &USDC)), self.lamports(&r));
        let m = self.relay_ok(self.hand_in_pair_ix(tokens, out, recipient(5)));
        assert_eq!(deposits(&m), vec![(out, owner(5))]);
        let (after, was) = (self.curve(), c.tail.rewards);
        assert_eq!((after.tail.rewards.held, after.tail.rewards.paid, after.tail.rewards.claims), (was.held - amount, was.paid + out, was.claims + 1));
        assert_eq!((after.reserves(), after.fees_owed, after.trades), (c.reserves(), c.fees_owed, c.trades));
        assert_eq!((self.mint_account().supply, self.ring_tokens()), (supply - tokens, ring - tokens));
        assert_eq!((self.usdc(&ata(&r, &USDC)), self.lamports(&r)), (fees + self.relay_fee, sol - SIG_FEE));
        let ev = HandedIn { mint: self.mint, tokens, sol: out, fee: self.relay_fee, floor: was.held - amount, supply: supply - tokens, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        *self.burned.entry(self.mint).or_default() += tokens;
        self.check_books();
        out
    }
    fn borrow_pair_ix(&self, tokens: u64, key: &Pubkey, min_out: u64) -> Instruction {
        let p = self.token_payment(tokens).signing(borrow_terms(&self.mint, &self.tree, self.stake_fee, &recipient(6), key));
        self.borrow_pair_as_is(p, key, min_out)
    }
    fn borrow_pair_as_is(&self, p: Payment, key: &Pubkey, min_out: u64) -> Instruction {
        let mut metas = rings_curve::accounts::BorrowPair {
            borrow: self.borrow_accounts(key),
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::BorrowPair { min_out, to: recipient(6), relay_fee: self.stake_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// borrow_ok on a pair coin: the loan is USDC out of the pot, the relay fee still SOL out of the loan's pda
    fn borrow_pair_ok(&mut self, tokens: u64, key: &Keypair) -> u64 {
        let k = key.pubkey();
        self.fund_loan(&k, self.loan_rent() + self.stake_fee);
        let (was, supply, ring) = (self.curve().tail.rewards, self.mint_account().supply, self.ring_tokens());
        let amount = math::loan(was.held, was.paid, supply, tokens).unwrap();
        let r = self.relayer.pubkey();
        let (vault, sol) = (self.usdc(&pair_vault_of(&self.mint)), self.lamports(&r));
        let m = self.keyed(self.borrow_pair_ix(tokens, &k, amount), key).unwrap_or_else(|e| panic!("transaction failed: {e}"));
        assert_eq!(deposits(&m), vec![(amount, owner(6))]);
        let now = self.curve().tail.rewards;
        assert_eq!((now.held, now.paid, now.staked, now.stakes), (was.held - amount, was.paid + amount, was.staked + tokens, was.stakes + 1));
        assert_eq!((self.usdc(&pair_vault_of(&self.mint)), self.ring_tokens()), (vault - amount, ring - tokens));
        assert_eq!((self.lamports(&loan_of(&self.mint, &k)), self.lamports(&r)), (self.loan_rent(), sol + self.stake_fee - 2 * SIG_FEE));
        let ev = Borrowed { mint: self.mint, key: k, tokens, amount, fee: self.stake_fee, pot: now.held, lent: now.paid, locked: now.staked, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        self.out += self.stake_fee;
        self.check_books();
        amount
    }
    /// `amount` of the ring's USDC into the pair vault for key's loan
    fn repay_pair_ix(&self, amount: u64, key: &Pubkey, relay_fee: u64) -> Instruction {
        let p = self.transfer(&[Leg::Tokens(amount, USDC, pair_vault_of(&self.mint))], &notes()).signing(repay_terms(&self.mint, key));
        self.repay_pair_as_is(p, key, relay_fee)
    }
    fn repay_pair_as_is(&self, p: Payment, key: &Pubkey, relay_fee: u64) -> Instruction {
        let mut metas =
            rings_curve::accounts::RepayPair { repay: self.repay_accounts(key), pair: pair_config_of(&USDC), pair_mint: USDC, pair_vault: pair_vault_of(&self.mint) }
                .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::RepayPair { tokens_to: recipient(42), sol_to: recipient(43), spl_bump: 255, relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// pays key's USDC loan back: tokens for recipient(42), the loan's SOL less `relay_fee` for recipient(43)
    fn repay_pair_ok(&mut self, key: &Keypair, relay_fee: u64) -> u64 {
        let k = key.pubkey();
        let (l, was) = (self.loan_account(&k), self.curve().tail.rewards);
        let opened = self.lamports(&loan_of(&self.mint, &k));
        let r = self.relayer.insecure_clone();
        let (vault, sol) = (self.usdc(&pair_vault_of(&self.mint)), self.lamports(&r.pubkey()));
        let m = self.ok(&[self.repay_pair_ix(l.owed, &k, relay_fee)], &[&r, key]);
        assert_eq!(deposits(&m), vec![(l.tokens, owner(42)), (opened - relay_fee, owner(43))]);
        let now = self.curve().tail.rewards;
        assert_eq!((now.held, now.paid, now.staked, now.stakes), (was.held + l.owed, was.paid - l.owed, was.staked - l.tokens, was.stakes - 1));
        assert_eq!((self.usdc(&pair_vault_of(&self.mint)), self.lamports(&r.pubkey())), (vault + l.owed, sol + relay_fee - 2 * SIG_FEE));
        let ev = Repaid { mint: self.mint, key: k, tokens: l.tokens, amount: l.owed, fee: relay_fee, back: opened - relay_fee, pot: now.held, lent: now.paid, locked: now.staked, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        self.out += relay_fee;
        self.check_books();
        l.owed
    }
    fn payout_pair_ix(&self, key: &Pubkey, record: RingRecipient, next: [u8; 32], relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::PayoutPair {
            payout: rings_curve::accounts::PayoutRing {
                curve: curve_of(&self.mint),
                sol_vault: vault_of(&self.mint),
                stake: stake_of(&self.mint, key),
                tree: self.tree,
                pool_sol: self.pool_sol,
                ring_config: RING_CONFIG,
                pool_program: POOL_PROGRAM,
                system_program: Pubkey::default(),
                config: config(),
                relayer: self.relayer.pubkey(),
            },
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
            relayer_pair: ata(&self.relayer.pubkey(), &USDC),
            token_program: SPL_TOKEN,
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::PayoutPair { record, next, relay_fee }.data(), metas)
    }
    /// next payout in USDC to records[i], `fee` (USDC) to the relayer. Clears whatever refill fee the stake owed and
    /// leaves its float alone. Returns what it sent
    fn payout_pair_ok(&mut self, key: &Pubkey, records: &[RingRecipient], i: usize, fee: u64) -> u64 {
        let heads = chain(records);
        let (s, held, owed) = (self.stake_account(key), self.curve().tail.rewards.held, self.owed_now(key));
        let r = self.relayer.pubkey();
        let (spare, fees) = (self.stake_spare(key), self.usdc(&ata(&r, &USDC)));
        let m = self.relay_ok(self.payout_pair_ix(key, records[i].clone(), heads[i + 1], fee));
        assert_eq!(held - self.curve().tail.rewards.held, owed);
        let amount = owed - fee;
        assert_eq!(deposits(&m), vec![(amount, Pubkey::new_from_array(records[i].owner_utxo_hash))]);
        let after = self.stake_account(key);
        assert_eq!((after.owed, after.fee_due, after.head, after.payouts, after.paid), (0, 0, heads[i + 1], s.payouts + 1, s.paid + amount));
        assert_eq!((self.stake_spare(key), self.usdc(&ata(&r, &USDC))), (spare, fees + fee));
        assert_eq!(events(&m), vec![PayoutEvent { mint: self.mint, key: *key, index: s.payouts, amount, fee, time: self.now() }.data()]);
        self.check_books();
        amount
    }
    fn unstake_pair_ix(&self, key: &Pubkey, relayer: &Pubkey, relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::UnstakePair {
            unstake: rings_curve::accounts::Unstake {
                curve: curve_of(&self.mint),
                mint: self.mint,
                sol_vault: vault_of(&self.mint),
                token_vault: token_vault_of(&self.mint),
                stake: stake_of(&self.mint, key),
                key: *key,
                tree: self.tree,
                pool_sol: self.pool_sol,
                pool_tokens: ring_tokens(&self.mint),
                ring_config: RING_CONFIG,
                pool_program: POOL_PROGRAM,
                token_program: SPL_TOKEN,
                system_program: Pubkey::default(),
                config: config(),
                due_to: self.relayer.pubkey(),
                relayer: *relayer,
            },
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
        }
        .to_account_metas(None);
        let data = rings_curve::instruction::UnstakePair { tokens_to: recipient(40), pair_to: recipient(42), sol_to: recipient(41), spl_bump: 255, relay_fee }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// unstake signed by `key`, sent by the relayer: tokens back for recipient(40), the USDC earned for
    /// recipient(42), the stake's SOL less fee_due and the relay fee for recipient(41). Returns the USDC
    fn unstake_pair_ok(&mut self, key: &Keypair, relay_fee: u64) -> u64 {
        let (s, c, owed) = (self.stake_account(&key.pubkey()), self.curve(), self.owed_now(&key.pubkey()));
        let at = stake_of(&self.mint, &key.pubkey());
        let opened = self.lamports(&at);
        let r = self.relayer.insecure_clone();
        let before = self.lamports(&r.pubkey());
        let m = self.ok(&[self.unstake_pair_ix(&key.pubkey(), &r.pubkey(), relay_fee)], &[&r, key]);
        let after = self.curve();
        assert_eq!(c.tail.rewards.held - after.tail.rewards.held, owed);
        let fees = s.fee_due + relay_fee;
        let mut paid = vec![(s.tokens, owner(40))];
        if owed > 0 {
            paid.push((owed, owner(42)));
        }
        if opened > fees {
            paid.push((opened - fees, owner(41)));
        }
        assert_eq!(deposits(&m), paid);
        assert!(self.svm.get_account(&at).is_none_or(|a| a.lamports == 0 && a.data.is_empty()));
        assert_eq!(self.lamports(&r.pubkey()), before + fees - 2 * SIG_FEE);
        assert_eq!((after.tail.rewards.staked, after.tail.rewards.stakes), (c.tail.rewards.staked - s.tokens, c.tail.rewards.stakes - 1));
        assert_eq!(after.tail.rewards.paid, c.tail.rewards.paid + owed);
        let ev = UnstakeEvent { mint: self.mint, key: key.pubkey(), tokens: s.tokens, amount: owed, fee: fees, staked: after.tail.rewards.staked, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        self.out += fees;
        self.check_books();
        owed
    }
    fn claim_creator_pair_ix(&self, key: &Pubkey, relayer: &Pubkey, to: RingRecipient, relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::CreatorClaimPair {
            claim: rings_curve::accounts::CreatorClaim {
                curve: curve_of(&self.mint),
                sol_vault: vault_of(&self.mint),
                key: *key,
                tree: self.tree,
                pool_sol: self.pool_sol,
                ring_config: RING_CONFIG,
                pool_program: POOL_PROGRAM,
                system_program: Pubkey::default(),
                relayer: *relayer,
            },
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            pool_pair: ring_tokens(&USDC),
            relayer_pair: ata(relayer, &USDC),
            token_program: SPL_TOKEN,
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::ClaimCreatorPair { to, relay_fee }.data(), metas)
    }
    fn claim_fees_pair_ix(&self, authority: &Pubkey, to: &Pubkey) -> Instruction {
        let metas = rings_curve::accounts::ClaimFeesPair {
            authority: *authority,
            program: rings_curve::ID,
            program_data: programdata(),
            curve: curve_of(&self.mint),
            pair_mint: USDC,
            pair_vault: pair_vault_of(&self.mint),
            to: *to,
            token_program: SPL_TOKEN,
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::ClaimFeesPair {}.data(), metas)
    }
    /// the relayer opens the exit account, then exit_pair takes `amount` of the ring's USDC through it to `to`
    fn exit_pair_ixs(&self, to: &Pubkey, amount: u64, relay_fee: u64) -> Vec<Instruction> {
        let (relayer, vault) = (self.relayer.pubkey(), exit_vault_of(to));
        let exit_tokens = ata(&vault, &USDC);
        let open = Instruction::new_with_bytes(
            ATA_PROGRAM,
            &[1],
            vec![
                AccountMeta::new(relayer, true),
                AccountMeta::new(exit_tokens, false),
                AccountMeta::new_readonly(vault, false),
                AccountMeta::new_readonly(USDC, false),
                AccountMeta::new_readonly(Pubkey::default(), false),
                AccountMeta::new_readonly(SPL_TOKEN, false),
            ],
        );
        let p = self.transfer(&[Leg::Tokens(amount, USDC, exit_tokens)], &notes());
        let mut metas = rings_curve::accounts::ExitPair {
            relayer,
            to: *to,
            exit_vault: vault,
            pair: pair_config_of(&USDC),
            pair_mint: USDC,
            exit_tokens,
            to_tokens: ata(to, &USDC),
            relayer_tokens: ata(&relayer, &USDC),
            pool_program: POOL_PROGRAM,
            token_program: SPL_TOKEN,
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        vec![open, Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::ExitPair { relay_fee, payment: p.data }.data(), metas)]
    }
}

#[test]
fn usdc_coins_open_at_5k_bond_at_34k_and_their_boost_fits_under_what_no_sale_takes_out() {
    let (base, tokens_end, curve_tokens) = pair_shape();
    let target = PAIR_Y0 as u128 * PAIR_Y0 as u128 * 5 / 34;
    assert!((tokens_end as u128).pow(2) >= target && ((tokens_end - 1) as u128).pow(2) < target);
    // y0 = 34/29 of supply, that's what makes the curve's last price the pool's first
    assert!(PAIR_Y0.abs_diff(math::TOTAL_SUPPLY / 29 * 34) < 1_000_000);
    assert_eq!(PAIR_BASE as u128 * 1_000_000, PAIR_Y0 as u128 * 5);
    let start = math::Reserves::starting(base, tokens_end, curve_tokens);
    assert_eq!(start.market_cap(math::TOTAL_SUPPLY), 5_000 * USD);
    let reserve = ((start.x() * start.y()).div_ceil(tokens_end as u128) - base as u128) as u64;
    let end = math::Reserves { sol_reserve: reserve, tokens_for_sale: 0, ..start };
    let mc = end.market_cap(math::TOTAL_SUPPLY);
    assert!(mc.abs_diff(34_000 * USD) < USD, "{mc}");
    let pool = (reserve as u128 * math::TOTAL_SUPPLY as u128 / (math::TOTAL_SUPPLY - curve_tokens) as u128) as u64;
    assert!(pool.abs_diff(mc) < USD, "{pool} {mc}");
    // ~72.3% sold on the curve for ~$9,424
    assert!(curve_tokens > math::TOTAL_SUPPLY / 1_000 * 722 && curve_tokens < math::TOTAL_SUPPLY / 1_000 * 724, "{curve_tokens}");
    assert!(reserve > 9_424 * USD && reserve < 9_425 * USD, "{reserve}");
    let stuck = math::stuck(base, tokens_end, curve_tokens).unwrap();
    assert_eq!(stuck as u128, reserve as u128 * (math::TOTAL_SUPPLY - curve_tokens) as u128 / math::TOTAL_SUPPLY as u128);
    assert!(stuck > 2_612 * USD && stuck < 2_613 * USD && PAIR_BOOST < stuck, "{stuck}");
    // and the SOL shape through the same function
    let sol_stuck = math::stuck(math::BASE_SOL, math::TOKENS_END, math::CURVE_TOKENS).unwrap();
    assert!(sol_stuck > math::BOOST_SOL && sol_stuck < 19 * SOL, "{sol_stuck}");
    assert_eq!(math::stuck(0, tokens_end, curve_tokens), None);
    assert_eq!(math::stuck(base, tokens_end, math::TOTAL_SUPPLY), None);
}

#[test]
fn only_the_upgrade_authority_sets_a_pair_and_only_on_a_shape_that_holds() {
    let mut e = Env::new();
    e.open_usdc();
    let (a, r) = (e.authority.insecure_clone(), e.relayer.insecure_clone());
    e.fails(&[e.set_pair_ix(&r.pubkey(), &USDC, usdc_pair())], &[&r], "NotUpgradeAuthority");
    let (base, tokens_end, curve_tokens) = pair_shape();
    let stuck = math::stuck(base, tokens_end, curve_tokens).unwrap();
    for args in [
        PairArgs { swap_program: Pubkey::default(), ..usdc_pair() },
        PairArgs { swap_program: rings_curve::ID, ..usdc_pair() },
        PairArgs { boost: 0, ..usdc_pair() },
        PairArgs { boost: stuck, ..usdc_pair() },
        PairArgs { base: 0, ..usdc_pair() },
        PairArgs { tokens_end: 0, ..usdc_pair() },
        PairArgs { curve_tokens: math::TOTAL_SUPPLY, ..usdc_pair() },
    ] {
        e.fails(&[e.set_pair_ix(&a.pubkey(), &USDC, args)], &[&a], "BadPair");
    }
    // SOL isn't a pair coin
    e.fails(&[e.set_pair_ix(&a.pubkey(), &native_mint::ID, usdc_pair())], &[&a], "BadPair");
    let m = e.ok(&[e.set_pair_ix(&a.pubkey(), &USDC, usdc_pair())], &[&a]);
    let p = e.pair_config();
    assert_eq!((p.mint, p.swap_program, p.base, p.tokens_end, p.curve_tokens, p.boost), (USDC, SWAP, base, tokens_end, curve_tokens, PAIR_BOOST));
    assert_eq!((p.max_relay_fee, p.max_payout_fee, p.payout_min), (PAIR_RELAY_CAP, PAIR_PAYOUT_CAP, PAIR_PAYOUT_MIN));
    assert_eq!(events(&m), vec![PairSet { mint: USDC, swap_program: SWAP, base, tokens_end, curve_tokens, boost: PAIR_BOOST }.data()]);
    let route_usdc = TokenAccount::try_deserialize(&mut e.svm.get_account(&ata(&route_pda(), &USDC)).unwrap().data.as_slice()).unwrap();
    assert_eq!((route_usdc.mint, route_usdc.owner, route_usdc.amount), (USDC, route_pda(), 0));
    // a coin keeps the shape and boost it was made with, the program and caps change for all of them
    let mint = e.create_pair_launch(Launch::default()).0;
    e.ok(&[e.set_pair_ix(&a.pubkey(), &USDC, PairArgs { boost: PAIR_BOOST / 2, base: base * 2, max_relay_fee: 1, ..usdc_pair() })], &[&a]);
    e.mint = mint;
    let c = e.curve();
    assert_eq!((c.tail.pair, c.base_sol), (Pair { mint: USDC, boost: PAIR_BOOST }, base));
    assert_eq!((e.pair_config().boost, e.pair_config().max_relay_fee), (PAIR_BOOST / 2, 1));
}

#[test]
fn a_pair_coin_starts_on_the_pairs_shape_with_its_pair_vault_and_the_relayer_breaks_even() {
    let mut e = Env::new();
    e.open_usdc();
    let (a, r) = (e.authority.insecure_clone(), e.relayer.insecure_clone());
    // no pair config yet
    let fresh = Keypair::new();
    let p = e.sol_payment_to(e.pair_creation_cost() + e.vault_rent(), vault_of(&fresh.pubkey()));
    e.fails(&[e.create_pair_ix(&fresh.pubkey(), p, Launch::default())], &[&r, &fresh], "AccountNotInitialized");
    e.ok(&[e.set_pair_ix(&a.pubkey(), &USDC, usdc_pair())], &[&a]);
    let (mint, m) = e.create_pair_launch(holders());
    e.mint = mint;
    let c = e.curve();
    let (base, tokens_end, curve_tokens) = pair_shape();
    assert_eq!(c.reserves(), math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::starting(base, tokens_end, curve_tokens) });
    assert_eq!((c.tail.pair, c.paired(), c.boost_total()), (Pair { mint: USDC, boost: PAIR_BOOST }, true, PAIR_BOOST));
    assert_eq!(e.svm.get_account(&curve_of(&mint)).unwrap().data.len(), 284);
    let vault = TokenAccount::try_deserialize(&mut e.svm.get_account(&pair_vault_of(&mint)).unwrap().data.as_slice()).unwrap();
    assert_eq!((vault.mint, vault.owner, vault.amount), (USDC, curve_of(&mint), 0));
    let logged = events(&m);
    assert!(logged[0].starts_with(CurveCreated::DISCRIMINATOR));
    assert_eq!(logged[1], Paired { mint, pair: USDC }.data());
    e.check_books();
    // creator coins sign the key together with the pair mint, a SOL create's terms don't do
    let key = Pubkey::new_unique();
    let (mint, _) = e.create_pair_launch(creator(key));
    e.mint = mint;
    assert_eq!((e.curve().tail.rewards.key, e.curve().tail.pair.mint), (key, USDC));
    let fresh = Keypair::new();
    let p = e.sol_payment_to(e.pair_creation_cost() + e.vault_rent(), vault_of(&fresh.pubkey()));
    let sol_terms = solana_sha256_hasher::hash(&[CREATE_TERMS, fresh.pubkey().as_ref(), key.as_ref()].concat()).to_bytes();
    e.fails(&[e.create_pair_ix(&fresh.pubkey(), p.clone().signing(sol_terms), creator(key))], &[&r, &fresh], "TermsNotSigned");
    // a signed payment is some buy's, a plain create would hand its SOL to the relayer
    e.fails(&[e.create_pair_ix(&fresh.pubkey(), p.signing([9; 32]), Launch::default())], &[&r, &fresh], "BadPayment");
    // a mint with no pair config
    let other = Pubkey::new_unique();
    e.mint_at(other, 6, 0);
    let p = e.sol_payment_to(e.pair_creation_cost() + e.vault_rent(), vault_of(&fresh.pubkey()));
    let mut ix = e.create_pair_ix(&fresh.pubkey(), p, Launch::default());
    ix.accounts[13].pubkey = pair_config_of(&other);
    ix.accounts[14].pubkey = other;
    e.fails(&[ix], &[&r, &fresh], "AccountNotInitialized");
    // SOL coins stay as they were
    e.mint = e.mints[0];
    assert_eq!((e.svm.get_account(&curve_of(&e.mint)).unwrap().data.len(), e.curve().paired()), (244, false));
}

#[test]
fn pair_trades_pay_in_sol_swap_through_the_pairs_program_and_run_the_curve_in_usdc() {
    let mut e = Env::paired(Launch::default());
    e.after_creation(1);
    e.relay_fee = 10_000;
    let a = e.buy_pair_paying(10 * SOL);
    let b = e.buy_pair_paying(3 * SOL);
    e.sell_pair_paying(a / 2);
    e.sell_pair_paying(b);
    assert_eq!(e.curve().trades, 4);
    assert_eq!(e.lamports(&vault_of(&e.mint)), e.vault_rent());
    // relay fee cap, both slippage limits
    e.relay_fee = MAX_RELAY_FEE + 1;
    e.relay_fails(e.buy_pair_ix(SOL, 0, recipient(1), None, 1), "BadRelayFee");
    e.relay_fails(e.sell_pair_ix(a / 4, 0, recipient(3), 1), "BadRelayFee");
    e.relay_fee = 10_000;
    let spend = SOL - e.relay_fee;
    let q = math::buy(&e.curve().trading(e.now()), e.quote(spend, true)).unwrap();
    e.relay_fails(e.buy_pair_ix(SOL, q.tokens_out + 1, recipient(1), None, 1), "Slippage");
    let s = math::sell(&e.curve().trading(e.now()), a / 4).unwrap();
    let sol = e.quote(s.sol_out, false);
    e.relay_fails(e.sell_pair_ix(a / 4, sol - e.relay_fee + 1, recipient(3), 1), "Slippage");
    // SOL someone sent to the wSOL address goes to the relayer first, the trade still goes through
    e.svm.set_account(wsol(), Account { lamports: 5_000, data: vec![], owner: Pubkey::default(), executable: false, rent_epoch: 0 }).unwrap();
    let before = e.lamports(&e.relayer.pubkey());
    e.trade_ok(e.buy_pair_ix(SOL, 0, recipient(1), None, 1));
    assert_eq!(e.lamports(&e.relayer.pubkey()), before + e.relay_fee + 5_000 - SIG_FEE);
    e.check_books();
}

#[test]
fn a_listed_relayer_makes_and_trades_pair_coins_too() {
    let mut e = Env::paired(Launch::default());
    e.after_creation(1);
    e.relay_as_listed();
    e.relay_fee = 10_000;
    let a = e.buy_pair_paying(3 * SOL);
    e.sell_pair_paying(a / 2);
    e.create_pair_launch(Launch::default());
    e.check_books();
}

#[test]
fn a_pair_trade_refuses_a_swap_that_short_changes_it_or_one_the_payment_didnt_sign() {
    let mut e = Env::paired(Launch::default());
    e.relay_fee = 10_000;
    let held = e.buy_pair_paying(5 * SOL);
    let spend = SOL - e.relay_fee;
    let fair = rate(e.quote(spend, true), spend);
    let s = math::sell(&e.curve().trading(e.now()), held / 2).unwrap();
    let fair_sell = rate(e.quote(s.sol_out, false), s.sol_out);
    // all of the input spent, something landing, at the signed rate or better
    for (mode, needle) in [(HALF_IN, "BadRoute"), (NOTHING_OUT, "BadRoute"), (HALF_OUT, "BadRate")] {
        e.swap_mode(mode);
        e.relay_fails(e.buy_pair_ix(SOL, 0, recipient(1), None, fair * 99 / 100), needle);
        e.relay_fails(e.sell_pair_ix(held / 2, 0, recipient(3), fair_sell * 99 / 100), needle);
    }
    // a rate the payment signed that low is the trader's call
    e.swap_mode(HALF_OUT);
    e.trade_ok(e.buy_pair_ix(SOL, 0, recipient(1), None, fair / 3));
    e.check_books();
    e.swap_mode(HONEST);
    // the payment signs the rate
    let p = e.sol_payment(SOL).signing(pair_terms(BUY_PAIR_TERMS, &e.mint, &e.tree, e.relay_fee, &recipient(1), None, fair / 2));
    let (route, swap) = swap_route(&e.mint, true, fair);
    e.relay_fails(e.buy_pair_as_is(p, 0, recipient(1), None, route, swap), "TermsNotSigned");
    // routes the program can't use: no rate, account counts off, the amount nowhere in the data
    let signed = |e: &Env, min_rate: u64| e.sol_payment(SOL).signing(pair_terms(BUY_PAIR_TERMS, &e.mint, &e.tree, e.relay_fee, &recipient(1), None, min_rate));
    let edits: [fn(&mut Route); 4] = [|r| r.min_rate = 0, |r| r.accounts = 0, |r| r.accounts = 255, |r| r.amount_at = 20];
    for edit in edits {
        let (mut route, swap) = swap_route(&e.mint, true, fair);
        edit(&mut route);
        let ix = e.buy_pair_as_is(signed(&e, route.min_rate), 0, recipient(1), None, route, swap);
        e.relay_fails(ix, "BadRoute");
    }
    // only through the pair's program
    let mut ix = e.buy_pair_ix(SOL, 0, recipient(1), None, fair);
    ix.accounts[PAY_PAIR - 1].pubkey = CALLER;
    e.relay_fails(ix, "BadRoute");
    // output sent anywhere but the coin's pair vault never counts
    let (route, mut swap) = swap_route(&e.mint, true, fair);
    swap[5].pubkey = ata(&e.relayer.pubkey(), &USDC);
    e.relay_fails(e.buy_pair_as_is(signed(&e, fair), 0, recipient(1), None, route, swap), "BadRoute");
    // the route can't spend what the curve holds, only the route signs
    let p = e.token_payment(held / 2).signing(pair_terms(SELL_PAIR_TERMS, &e.mint, &e.tree, e.relay_fee, &recipient(3), None, 1));
    let (route, mut swap) = swap_route(&e.mint, false, 1);
    swap[4].pubkey = pair_vault_of(&e.mint);
    e.relay_fails(e.sell_pair_as_is(p, 0, recipient(3), route, swap), "Custom(4)");
    // the relayer signs the tx but that never reaches the swap, the mock would refuse a second signer
    let fair = rate(e.quote(spend, true), spend);
    let (route, mut swap) = swap_route(&e.mint, true, fair);
    swap[12] = AccountMeta::new(e.relayer.pubkey(), false);
    e.trade_ok(e.buy_pair_as_is(signed(&e, fair), 0, recipient(1), None, route, swap));
    e.check_books();
}

#[test]
fn sol_instructions_refuse_pair_coins_and_pair_instructions_refuse_sol_coins() {
    let mut e = Env::paired(floor());
    let (a, r) = (e.authority.insecure_clone(), e.relayer.insecure_clone());
    e.relay_fee = 10_000;
    let held = e.buy_pair_paying(5 * SOL);
    e.relay_fails(e.buy_ix(SOL, 0, recipient(1), None), "PairCoin");
    e.relay_fails(e.sell_ix(held / 2, 0, recipient(3)), "PairCoin");
    e.relay_fails(e.hand_in_ix(held / 2, 0, recipient(5)), "PairCoin");
    e.fails(&[e.claim_ix(&a.pubkey(), &a.pubkey())], &[&a], "PairCoin");
    #[cfg(feature = "devnet")]
    e.fails(&[e.close_ix(&a.pubkey(), &e.mint, &a.pubkey())], &[&a], "PairCoin");
    // a holders pair coin: SOL payouts and unstakes
    e.mint = e.create_pair_launch(holders()).0;
    let got = e.buy_pair_paying(5 * SOL);
    let (key, recs) = (Keypair::new(), records(30, 2));
    e.stake_ok(got / 2, &key, &recs);
    e.relay_fails(e.payout_ix(&key.pubkey(), recs[0].clone(), chain(&recs)[1], 0), "PairCoin");
    e.fails(&[e.unstake_ix(&key.pubkey(), &r.pubkey(), 0)], &[&r, &key], "PairCoin");
    // a creator pair coin: SOL claims
    let creator_key = Keypair::new();
    e.mint = e.create_pair_launch(creator(creator_key.pubkey())).0;
    e.buy_pair_paying(5 * SOL);
    e.fails(&[e.claim_creator_ix(&creator_key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &creator_key], "PairCoin");
    // the SOL coin Env::new made. Its USDC account is there so the pair constraint is what refuses it
    e.mint = e.mints[0];
    let sol_coin_usdc = e.token_account(&curve_of(&e.mint), &USDC, 0);
    e.usdc_accounts.push(sol_coin_usdc);
    e.relay_fails(e.buy_pair_ix(SOL, 0, recipient(1), None, 1), "NotPaired");
    e.relay_fails(e.sell_pair_ix(MIN_STAKE, 0, recipient(3), 1), "NotPaired");
    e.relay_fails(e.hand_in_pair_ix(MIN_STAKE, 0, recipient(5)), "NotPaired");
    let to = e.token_account(&Pubkey::new_unique(), &USDC, 0);
    e.usdc_accounts.push(to);
    e.fails(&[e.claim_fees_pair_ix(&a.pubkey(), &to)], &[&a], "NotPaired");
    // and fees never go to the vault they come from
    e.mint = e.mints[e.mints.len() - 1];
    e.fails(&[e.claim_fees_pair_ix(&a.pubkey(), &pair_vault_of(&e.mint))], &[&a], "ConstraintDuplicateMutableAccount");
    e.mint = e.mints[0];
    e.fails(&[e.claim_creator_pair_ix(&creator_key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &creator_key], "NotCreator");
    e.check_books();
    // loans: a pair coin's refuse the SOL ones, a SOL coin's the pair ones
    e.mint = e.create_pair_launch(loans()).0;
    let (got, lender) = (e.buy_pair_paying(5 * SOL), Keypair::new());
    e.borrow_pair_ok(got / 2, &lender);
    let other = Keypair::new();
    e.keyed_fails(e.borrow_ix(got / 4, &other.pubkey(), 0), &other, "PairCoin");
    e.fails(&[e.repay_ix(1, &lender.pubkey(), 0)], &[&r, &lender], "PairCoin");
    e.relay_fee = 0;
    e.mint = e.create_launch("Loans", "LEND", "", loans()).0;
    let (got, lender) = (e.buy_paying(10 * SOL, REWARDS_FEE), Keypair::new());
    let lent = e.borrow_ok(got / 2, &lender);
    let usdc = e.token_account(&curve_of(&e.mint), &USDC, 0);
    e.usdc_accounts.push(usdc);
    e.keyed_fails(e.borrow_pair_ix(got / 4, &other.pubkey(), 0), &other, "NotPaired");
    e.fails(&[e.repay_pair_ix(lent, &lender.pubkey(), 0)], &[&r, &lender], "NotPaired");
    e.check_books();
}

#[test]
fn a_pair_coin_bonds_in_usdc_its_leftover_goes_back_in_usdc_and_the_boost_spends_the_pairs_own() {
    let mut e = Env::paired(Launch::default());
    e.relay_fee = 10_000;
    e.buy_pair_paying(40 * SOL);
    // the rest of the curve is ~$5.2K, 100 SOL is ~$12.9K
    e.buy_pair_paying(100 * SOL);
    let c = e.curve();
    assert!(c.bonded);
    assert_eq!((c.tokens_for_sale, c.pool_tokens, c.base_sol), (0, math::TOTAL_SUPPLY - c.curve_tokens, 0));
    let who = Keypair::new();
    e.svm.airdrop(&who.pubkey(), SOL).unwrap();
    // before the pace has reached a step nothing's due
    e.after_bonding(1);
    e.fails(&[e.boost_ix()], &[&who], "NothingToBoost");
    let spent: u64 = [30, 150, 300].map(|t| e.boost_ok(&who, t).sol).iter().sum();
    assert_eq!(spent, PAIR_BOOST);
    e.fails(&[e.boost_ix()], &[&who], "NothingToBoost");
    // the pool trades on both ways
    let got = e.buy_pair_paying(2 * SOL);
    e.sell_pair_paying(got);
    e.check_books();
}

#[test]
fn a_pair_floor_fills_in_usdc_and_hand_ins_pay_usdc() {
    let mut e = Env::paired(floor());
    e.relay_fee = 10_000;
    let a = e.buy_pair_paying(20 * SOL);
    let b = e.buy_pair_paying(10 * SOL);
    let mut last = (e.curve().tail.rewards.held, e.mint_account().supply);
    e.relay_fee = 1_000;
    e.hand_in_pair_ok(a / 3);
    floor_held_up(&e, &mut last);
    e.relay_fee = 10_000;
    e.sell_pair_paying(b / 2);
    floor_held_up(&e, &mut last);
    e.relay_fee = 0;
    e.hand_in_pair_ok(b / 4);
    floor_held_up(&e, &mut last);
    // relay fee under the pair's cap, out at least the min
    e.relay_fee = PAIR_RELAY_CAP + 1;
    e.relay_fails(e.hand_in_pair_ix(a / 3, 0, recipient(5)), "BadRelayFee");
    e.relay_fee = 1_000;
    let amount = math::hand_in(e.curve().tail.rewards.held, e.mint_account().supply, a / 3).unwrap();
    e.relay_fails(e.hand_in_pair_ix(a / 3, amount - e.relay_fee + 1, recipient(5)), "Slippage");
    // in the pool too
    e.relay_fee = 10_000;
    e.buy_pair_paying(100 * SOL);
    assert!(e.curve().bonded);
    e.relay_fee = 1_000;
    e.hand_in_pair_ok(a / 3);
    floor_held_up(&e, &mut last);
    // a pair coin without a floor
    e.mint = e.create_pair_launch(holders()).0;
    let got = e.buy_pair_paying(5 * SOL);
    e.relay_fails(e.hand_in_pair_ix(got / 2, 0, recipient(5)), "NoFloor");
}

#[test]
fn a_pair_loans_pot_fills_in_usdc_lends_usdc_and_takes_exactly_that_back() {
    let mut e = Env::paired(loans());
    e.relay_fee = 10_000;
    let a = e.buy_pair_paying(20 * SOL);
    let b = e.buy_pair_paying(10 * SOL);
    let mut last = (e.curve().tail.rewards.held, e.mint_account().supply);
    let (one, two, r) = (Keypair::new(), Keypair::new(), e.relayer.insecure_clone());
    let lent = e.borrow_pair_ok(a / 3, &one);
    lending_held_up(&e, &mut last);
    e.sell_pair_paying(b / 2);
    lending_held_up(&e, &mut last);
    // a unit short or over is refused, the loan's own SOL pays the relay fee
    for amount in [lent - 1, lent + 1] {
        e.fails(&[e.repay_pair_ix(amount, &one.pubkey(), 0)], &[&r, &one], "BadPayment");
    }
    e.fails(&[e.repay_pair_ix(lent, &one.pubkey(), MAX_RELAY_FEE + 1)], &[&r, &one], "BadRelayFee");
    // paid in SOL, in the coin's own tokens or into another coin's pair vault
    let (k, signed) = (one.pubkey(), repay_terms(&e.mint, &one.pubkey()));
    e.fails(&[e.repay_pair_as_is(e.sol_payment(lent).signing(signed), &k, 0)], &[&r, &one], "BadPayment");
    e.fails(&[e.repay_pair_as_is(e.token_payment(b / 4).signing(signed), &k, 0)], &[&r, &one], "TokensStayInRing");
    let (mint, other) = (e.mint, e.create_pair_launch(holders()).0);
    e.mint = mint;
    let elsewhere = e.transfer(&[Leg::Tokens(lent, USDC, pair_vault_of(&other))], &notes()).signing(signed);
    e.fails(&[e.repay_pair_as_is(elsewhere, &k, 0)], &[&r, &one], "TokensStayInRing");
    // and a borrow's payment brings the coin's tokens, no USDC or SOL
    let three = Keypair::new();
    e.fund_loan(&three.pubkey(), e.loan_rent() + e.stake_fee);
    let theirs = borrow_terms(&mint, &e.tree, e.stake_fee, &recipient(6), &three.pubkey());
    let usdc = e.transfer(&[Leg::Tokens(1, USDC, pair_vault_of(&mint))], &notes()).signing(theirs);
    e.keyed_fails(e.borrow_pair_as_is(usdc, &three.pubkey(), 0), &three, "TokensStayInRing");
    e.keyed_fails(e.borrow_pair_as_is(e.sol_payment(SOL).signing(theirs), &three.pubkey(), 0), &three, "BadPayment");
    e.check_books();
    assert_eq!(e.repay_pair_ok(&one, 10_000), lent);
    lending_held_up(&e, &mut last);
    // in the pool too, the same tokens borrow more
    e.buy_pair_paying(100 * SOL);
    assert!(e.curve().bonded);
    assert!(e.borrow_pair_ok(a / 3, &two) > lent);
    lending_held_up(&e, &mut last);
    e.repay_pair_ok(&two, 0);
    // a pair coin without loans
    e.mint = e.create_pair_launch(floor()).0;
    let got = e.buy_pair_paying(5 * SOL);
    e.keyed_fails(e.borrow_pair_ix(got / 2, &one.pubkey(), 0), &one, "NoLoans");
}

#[test]
fn pair_stakers_earn_usdc_and_unstaking_hands_back_tokens_usdc_and_the_float() {
    let mut e = Env::paired(holders());
    e.relay_fee = 10_000;
    let got = e.buy_pair_paying(20 * SOL);
    let (key, recs) = (Keypair::new(), records(30, 3));
    e.stake_keeps = 5_000;
    e.stake_ok(got / 2, &key, &recs);
    e.buy_pair_paying(30 * SOL);
    // what comes in during an hour streams out over the next
    e.clock(START + 2 * HOUR + 600);
    assert!(e.owed_now(&key.pubkey()) > PAIR_PAYOUT_MIN);
    e.payout_pair_ok(&key.pubkey(), &recs, 0, 5_000);
    let heads = chain(&recs);
    e.relay_fails(e.payout_pair_ix(&key.pubkey(), recs[1].clone(), heads[2], 0), "PaidThisHour");
    // refills stay SOL, one the float can't cover waits for the next payout, which clears it
    let r = e.relayer.insecure_clone();
    let fresh = records(50, 2);
    assert_eq!(e.stake_spare(&key.pubkey()), 5_000);
    e.refill_ok(&key, &fresh, 6_000);
    assert_eq!(e.stake_account(&key.pubkey()).fee_due, 1_000);
    e.buy_pair_paying(30 * SOL);
    e.clock(START + 4 * HOUR + 600);
    let heads = chain(&fresh);
    e.relay_fails(e.payout_pair_ix(&key.pubkey(), fresh[0].clone(), heads[1], PAIR_PAYOUT_CAP + 1), "BadRelayFee");
    e.relay_fails(e.payout_pair_ix(&key.pubkey(), recs[1].clone(), chain(&recs)[2], 0), "BadRecord");
    e.payout_pair_ok(&key.pubkey(), &fresh, 0, 5_000);
    // and back out: tokens, USDC owed, the stake's SOL
    e.buy_pair_paying(10 * SOL);
    e.clock(START + 6 * HOUR + 600);
    e.fails(&[e.unstake_pair_ix(&key.pubkey(), &r.pubkey(), MAX_PAYOUT_FEE + 1)], &[&r, &key], "BadRelayFee");
    let owed = e.unstake_pair_ok(&key, 5_000);
    assert!(owed > 0);
    assert_eq!(e.curve().tail.rewards.stakes, 0);
    e.check_stakes(&[]);
}

#[test]
fn pair_creator_rewards_and_platform_fees_are_claimed_in_usdc() {
    let key = Keypair::new();
    let mut e = Env::paired(creator(key.pubkey()));
    e.relay_fee = 10_000;
    e.buy_pair_paying(20 * SOL);
    let (r, a) = (e.relayer.insecure_clone(), e.authority.insecure_clone());
    let held = e.curve().tail.rewards.held;
    let fees = e.usdc(&ata(&r.pubkey(), &USDC));
    e.fails(&[e.claim_creator_pair_ix(&key.pubkey(), &r.pubkey(), recipient(9), PAIR_RELAY_CAP + 1)], &[&r, &key], "BadRelayFee");
    let other = Keypair::new();
    e.fails(&[e.claim_creator_pair_ix(&other.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &other], "NotCreator");
    let m = e.ok(&[e.claim_creator_pair_ix(&key.pubkey(), &r.pubkey(), recipient(9), 1_000)], &[&r, &key]);
    assert_eq!(deposits(&m), vec![(held - 1_000, owner(9))]);
    assert_eq!((e.usdc(&ata(&r.pubkey(), &USDC)), e.curve().tail.rewards.held), (fees + 1_000, 0));
    assert_eq!(events(&m), vec![CreatorClaimed { mint: e.mint, index: 0, amount: held - 1_000, fee: 1_000, time: e.now() }.data()]);
    e.check_books();
    e.fails(&[e.claim_creator_pair_ix(&key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &key], "NothingOwed");
    // platform fees: the upgrade authority, to any USDC account
    let to = e.token_account(&Pubkey::new_unique(), &USDC, 0);
    e.usdc_accounts.push(to);
    let owed = e.curve().fees_owed;
    e.fails(&[e.claim_fees_pair_ix(&r.pubkey(), &to)], &[&r], "NotUpgradeAuthority");
    let m = e.ok(&[e.claim_fees_pair_ix(&a.pubkey(), &to)], &[&a]);
    assert_eq!((e.usdc(&to), e.curve().fees_owed), (owed, 0));
    assert_eq!(events(&m), vec![FeesClaimed { mint: e.mint, amount: owed, to }.data()]);
    e.check_books();
    e.fails(&[e.claim_fees_pair_ix(&a.pubkey(), &to)], &[&a], "NothingOwed");
}

#[test]
fn usdc_leaves_the_ring_only_for_the_wallet_the_proof_names() {
    let mut e = Env::paired(Launch::default());
    let r = e.relayer.insecure_clone();
    let to = Pubkey::new_unique();
    let to_tokens = e.token_account(&to, &USDC, 0);
    e.usdc_accounts.extend([to_tokens, ata(&exit_vault_of(&to), &USDC)]);
    let (ring, fees, sol) = (e.usdc(&ring_tokens(&USDC)), e.usdc(&ata(&r.pubkey(), &USDC)), e.lamports(&r.pubkey()));
    let (amount, fee) = (1_000 * USD, 20_000);
    e.ok(&e.exit_pair_ixs(&to, amount, fee), &[&r]);
    assert_eq!((e.usdc(&to_tokens), e.usdc(&ata(&r.pubkey(), &USDC)), e.usdc(&ring_tokens(&USDC))), (amount - fee, fees + fee, ring - amount));
    // the exit account opens and closes in the one tx, its rent goes back
    assert!(e.svm.get_account(&ata(&exit_vault_of(&to), &USDC)).is_none_or(|a| a.lamports == 0));
    assert_eq!(e.lamports(&r.pubkey()), sol - SIG_FEE);
    e.check_usdc();
    e.fails(&e.exit_pair_ixs(&to, amount, PAIR_RELAY_CAP + 1), &[&r], "BadRelayFee");
    e.fails(&e.exit_pair_ixs(&to, fee, fee), &[&r], "BadRelayFee");
    // never under a cpi
    let mut ixs = e.exit_pair_ixs(&to, amount, fee);
    ixs[1] = through(&ixs[1]);
    e.fails(&ixs, &[&r], "CalledByProgram");
    // the wallet's token account has to be its own, and the proof names the wallet
    let stranger = Pubkey::new_unique();
    let theirs = e.token_account(&stranger, &USDC, 0);
    e.usdc_accounts.push(theirs);
    let mut ixs = e.exit_pair_ixs(&to, amount, fee);
    ixs[1].accounts[6].pubkey = theirs;
    e.fails(&ixs, &[&r], "ConstraintTokenOwner");
    let mut ixs = e.exit_pair_ixs(&to, amount, fee);
    ixs[1].accounts[1].pubkey = stranger;
    e.fails(&ixs, &[&r], "ConstraintSeeds");
    e.check_usdc();
}

#[test]
fn a_usdc_top_up_exits_to_the_relayer() {
    let mut e = Env::paired(Launch::default());
    let r = e.relayer.insecure_clone();
    let mine = ata(&r.pubkey(), &USDC);
    e.usdc_accounts.push(ata(&exit_vault_of(&r.pubkey()), &USDC));
    let (ring, fees, sol) = (e.usdc(&ring_tokens(&USDC)), e.usdc(&mine), e.lamports(&r.pubkey()));
    // to_tokens is relayer_tokens here, all of it is the fee
    e.ok(&e.exit_pair_ixs(&r.pubkey(), 30_000, 0), &[&r]);
    assert_eq!((e.usdc(&mine), e.usdc(&ring_tokens(&USDC))), (fees + 30_000, ring - 30_000));
    assert_eq!(e.lamports(&r.pubkey()), sol - SIG_FEE);
    e.check_usdc();
}

#[test]
fn a_pair_coins_first_buy_swaps_the_creators_sol_in_the_same_ix() {
    let mut e = Env::paired(Launch::default());
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new_from_array([0x7e; 32]));
    let buy = 5 * SOL;
    let got = e.quote(buy, true);
    let (base, tokens_end, curve_tokens) = pair_shape();
    let q = math::buy(&math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::starting(base, tokens_end, curve_tokens) }, got).unwrap();
    let before = e.lamports(&r.pubkey());
    let m = e.ok(&e.create_and_buy_pair_ixs(&mint.pubkey(), buy, &recipient(1), floor(), rate(got, buy)), &[&r, &mint]);
    assert_eq!(e.lamports(&r.pubkey()), before, "the relayer breaks even");
    e.book_pair_coin(mint.pubkey());
    e.mint = mint.pubkey();
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    assert!(events(&m).contains(&Swapped { mint: e.mint, buy: true, sol: buy, pair: got }.data()));
    let c = e.curve();
    let part = math::rewards_part(q.fee, REWARDS_FEE);
    assert_eq!((c.sol_reserve, c.fees_owed, c.tail.rewards.held, c.trades), (q.net, q.fee - part, part, 1));
    assert_eq!(e.svm.get_account(&curve_of(&e.mint)).unwrap().data.len(), 284);
    e.check_books();
    // never one that fills the curve or a swap that short changes it
    let big = Keypair::new_from_array([0x7f; 32]);
    e.fails(&e.create_and_buy_pair_ixs(&big.pubkey(), 200 * SOL, &recipient(1), floor(), 1), &[&r, &big], "FirstBuyFills");
    e.swap_mode(HALF_OUT);
    let got = e.quote(buy, true);
    e.fails(&e.create_and_buy_pair_ixs(&big.pubkey(), buy, &recipient(1), floor(), rate(got, buy)), &[&r, &big], "BadRate");
    e.swap_mode(HONEST);
    // a creator key gets signed too
    let key = Pubkey::new_unique();
    let got = e.quote(buy, true);
    e.ok(&e.create_and_buy_pair_ixs(&big.pubkey(), buy, &recipient(1), creator(key), rate(got, buy)), &[&r, &big]);
    e.book_pair_coin(big.pubkey());
    e.mint = big.pubkey();
    assert_eq!(e.curve().tail.rewards.key, key);
    e.check_books();
}

#[test]
fn pair_compute_units_leave_room_for_the_pool_and_a_real_swap() {
    let mut e = Env::paired(holders());
    let r = e.relayer.insecure_clone();
    let mint = Keypair::new_from_array([0x7a; 32]);
    let p = e.sol_payment_to(e.pair_creation_cost() + e.vault_rent(), vault_of(&mint.pubkey()));
    let create = e.ok(&[budget(400_000), e.create_pair_ix(&mint.pubkey(), p, floor())], &[&r, &mint]).compute_units_consumed;
    e.ok(&[e.open_ring_tokens_ix(&mint.pubkey())], &[&r]);
    e.book_pair_coin(mint.pubkey());
    let first_mint = Keypair::new_from_array([0x7b; 32]);
    let got = e.quote(SOL, true);
    let first = e.ok(&e.create_and_buy_pair_ixs(&first_mint.pubkey(), SOL, &recipient(1), floor(), rate(got, SOL)), &[&r, &first_mint]).compute_units_consumed;
    e.book_pair_coin(first_mint.pubkey());
    e.relay_fee = 10_000;
    let buy = e.relay_ok(e.buy_pair_ix(5 * SOL, 0, recipient(1), None, 1)).compute_units_consumed;
    e.out += e.relay_fee;
    let held = e.ring_tokens();
    let sell = e.relay_ok(e.sell_pair_ix(held / 2, 0, recipient(3), 1)).compute_units_consumed;
    e.out += e.relay_fee;
    let key = Keypair::new_from_array([0x7c; 32]);
    let recs = records(70, 2);
    e.stake_ok(held / 4, &key, &recs);
    e.buy_pair_paying(20 * SOL);
    e.clock(START + 2 * HOUR + 600);
    let payout = e.relay_ok(e.payout_pair_ix(&key.pubkey(), recs[0].clone(), chain(&recs)[1], 5_000)).compute_units_consumed;
    e.clock(START + 4 * HOUR);
    let unstake = e.ok(&[e.unstake_pair_ix(&key.pubkey(), &r.pubkey(), 0)], &[&r, &key]).compute_units_consumed;
    let bond = e.relay_ok(e.buy_pair_ix(150 * SOL, 0, recipient(3), Some(recipient(4)), 1)).compute_units_consumed;
    e.out += e.relay_fee;
    e.mint = mint.pubkey();
    let got = e.buy_pair_paying(20 * SOL);
    e.relay_fee = 1_000;
    let hand_in = e.relay_ok(e.hand_in_pair_ix(got / 4, 0, recipient(5))).compute_units_consumed;
    *e.burned.entry(e.mint).or_default() += got / 4;
    let to = Pubkey::new_unique();
    let to_tokens = e.token_account(&to, &USDC, 0);
    e.usdc_accounts.push(to_tokens);
    let exit = e.ok(&e.exit_pair_ixs(&to, 10 * USD, 0), &[&r]).compute_units_consumed;
    e.check_books();
    // NOTE: mock pool and mock swap, the real pool and CPMM come on top
    println!(
        "pair compute units with the mocks: create {create}, create with a first buy {first}, buy {buy}, sell {sell}, bonding buy {bond}, payout {payout}, unstake {unstake}, hand in {hand_in}, exit (+ its ata) {exit}"
    );
    assert!(create < 170_000 && first < 260_000 && buy < 140_000 && sell < 145_000 && bond < 160_000);
    assert!(payout < 65_000 && unstake < 85_000 && hand_in < 95_000 && exit < 70_000);
}

#[test]
fn pair_loans_compute_units_leave_room_for_the_pool() {
    let mut e = Env::paired(loans());
    e.relay_fee = 10_000;
    let got = e.buy_pair_paying(20 * SOL);
    let (r, key) = (e.relayer.insecure_clone(), Keypair::new_from_array([0x7d; 32]));
    e.fund_loan(&key.pubkey(), e.loan_rent() + e.stake_fee);
    let borrow = e.keyed(e.borrow_pair_ix(got / 4, &key.pubkey(), 0), &key).unwrap().compute_units_consumed;
    let owed = e.loan_account(&key.pubkey()).owed;
    let repay = e.ok(&[e.repay_pair_ix(owed, &key.pubkey(), 0)], &[&r, &key]).compute_units_consumed;
    println!("pair compute units with the mocks: borrow {borrow}, repay {repay}");
    assert!(borrow < 95_000 && repay < 100_000);
}

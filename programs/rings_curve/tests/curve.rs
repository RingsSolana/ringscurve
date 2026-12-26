//! rings_curve under litesvm. tests/mock_pool sits at the Helius pool address and moves what a ring deposit or
//! transfer would, the real pool runs in the web app's scripts/curve-ring-local-e2e.mjs against the local stack.
//! Build first, README.md's "Build and test" has the whole recipe: both rings_curve builds (full and devnet),
//! tests/mock_pool and tests/caller, then `cargo test -p rings_curve` with and without `--features devnet`. The
//! tests wont load a .so older than its sources. tests/mock_swap stands in for Raydium's CPMM, the pair coin tests
//! (pair/mod.rs) swap on it.
use anchor_lang::{
    prelude::{AccountMeta, Pubkey},
    pubkey,
    solana_program::instruction::Instruction,
    AccountDeserialize, AccountSerialize, AnchorDeserialize, AnchorSerialize, Discriminator, Event, InstructionData, Space, ToAccountMetas,
    __private::base64::{engine::general_purpose::STANDARD, Engine},
};
use anchor_spl::{
    associated_token::get_associated_token_address_with_program_id,
    token::{spl_token, Mint, TokenAccount},
};
use litesvm::{types::TransactionMetadata, LiteSVM};
use rings_curve::{
    link, math, Borrowed, Config, CreatorClaimed, Curve, HandedIn, Launch, Loan, Opening, OpeningSet, Payee, PayoutEvent, Refilled, RelayersSet, Repaid,
    RewardsSet, RingRecipient, Stake, StakeEvent, TradeEvent, UnstakeEvent, BORROW_TERMS, BUY_TERMS, CONFIG_SEED, CREATE_BUY_TERMS, CREATE_SPL_INTERFACE,
    CREATE_TERMS, CREATOR, CURVE_SEED, EXIT_SEED, FLOOR, HAND_IN_TERMS, HOLDERS, LOANS, LOAN_SEED, MAX_PAYOUT_FEE, MAX_RELAYERS, MAX_RELAY_FEE,
    METADATA_PROGRAM, METADATA_SEED, MIN_STAKE, NO_REWARDS, PAYOUT_MIN, POOL_PROGRAM, REFILL_SOL, REPAY_TERMS, RING_CONFIG, RING_DEPOSIT, RING_TRANSACT,
    SELL_TERMS, SOL_SEED, STAKE_SEED, STAKE_TERMS,
};
use solana_account::Account;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;

const BPF_UPGRADEABLE: Pubkey = pubkey!("BPFLoaderUpgradeab1e11111111111111111111111");
const ATA_PROGRAM: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const RENT_SYSVAR: Pubkey = pubkey!("SysvarRent111111111111111111111111111111111");
const PROTOCOL_CONFIG: Pubkey = pubkey!("EienwBSpsbAetT3RAAMzVA9rB5RHgCF7yTH7FFST6AK5");
const SPL_TOKEN: Pubkey = spl_token::ID;
/// tests/caller: cpi's the ix data as is into the program in account 0
const CALLER: Pubkey = Pubkey::new_from_array([0xca; 32]);
/// tests/mock_swap, takes CPMM's swap_base_input
const SWAP: Pubkey = Pubkey::new_from_array([0x5a; 32]);
/// one SOL as the curve counts it, devnet builds run at 1/100
const SOL: u64 = 1_000_000_000 / math::SOL_SCALE;
/// litesvm's fee per signature
const SIG_FEE: u64 = 5_000;
/// litesvm clock starts at 0, we start here
const START: i64 = 1_800_000_000;
/// all the ring's SOL, held in the mock's pool SOL acct
const RING_SOL: u64 = 100_000 * SOL;
/// TradeRing's own account count, the payment's accounts come after
const PAY: usize = 13;
/// same for ExitRing
const PAY_EXIT: usize = 5;
/// size of the metadata acct Metaplex creates + its creation fee
const METADATA_LEN: usize = 607;
const METADATA_FEE: u64 = 10_000_000;
/// 0.8% plain coin fee, 1.5% with rewards
const FEE: u16 = math::FEE_BPS;
const REWARDS_FEE: u16 = math::FEE_BPS + math::REWARDS_BPS;
/// legacy coins pay 1%
const OLD_FEE: u16 = 100;
const HOUR: i64 = math::WINDOW;

fn curve_of(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[CURVE_SEED, mint.as_ref()], &rings_curve::ID).0
}
fn vault_of(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[SOL_SEED, mint.as_ref()], &rings_curve::ID).0
}
fn exit_vault_of(to: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[EXIT_SEED, to.as_ref()], &rings_curve::ID).0
}
fn config() -> Pubkey {
    Pubkey::find_program_address(&[CONFIG_SEED], &rings_curve::ID).0
}
fn ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    get_associated_token_address_with_program_id(owner, mint, &SPL_TOKEN)
}
fn token_vault_of(mint: &Pubkey) -> Pubkey {
    ata(&curve_of(mint), mint)
}
fn metadata_of(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[METADATA_SEED, METADATA_PROGRAM.as_ref(), mint.as_ref()], &METADATA_PROGRAM).0
}
fn programdata() -> Pubkey {
    Pubkey::find_program_address(&[rings_curve::ID.as_ref()], &BPF_UPGRADEABLE).0
}
fn ring_auth() -> Pubkey {
    Pubkey::find_program_address(&[b"auth"], &POOL_PROGRAM).0
}
/// ring's token acct for `mint`: the mock's ["vault", mint] pda, owned by the "auth" pda
fn ring_tokens(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"vault", mint.as_ref()], &POOL_PROGRAM).0
}
/// pool's asset counter and per-mint registry, the mock never reads either
fn asset_counter() -> Pubkey {
    Pubkey::find_program_address(&[b"asset_counter"], &POOL_PROGRAM).0
}
fn registry_of(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"registry", mint.as_ref()], &POOL_PROGRAM).0
}
fn stake_of(mint: &Pubkey, key: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[STAKE_SEED, mint.as_ref(), key.as_ref()], &rings_curve::ID).0
}
fn holders() -> Launch {
    Launch { payee: Payee { kind: HOLDERS, key: Pubkey::default() }, ..Launch::default() }
}
fn creator(key: Pubkey) -> Launch {
    Launch { payee: Payee { kind: CREATOR, key }, ..Launch::default() }
}
fn floor() -> Launch {
    Launch { payee: Payee { kind: FLOOR, key: Pubkey::default() }, ..Launch::default() }
}
fn loans() -> Launch {
    Launch { payee: Payee { kind: LOANS, key: Pubkey::default() }, ..Launch::default() }
}
fn extra(bps: u16, launch: Launch) -> Launch {
    Launch { extra_bps: bps, ..launch }
}
fn loan_of(mint: &Pubkey, key: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[LOAN_SEED, mint.as_ref(), key.as_ref()], &rings_curve::ID).0
}
/// what a token borrows (pot + lent over the supply) went from `last` to now without dropping, `last` moves on
fn lending_held_up(e: &Env, last: &mut (u64, u64)) {
    let r = e.curve().tail.rewards;
    let now = (r.held + r.paid, e.mint_account().supply);
    assert!(now.0 as u128 * last.1 as u128 >= last.0 as u128 * now.1 as u128, "loan per token dropped: {last:?} -> {now:?}");
    *last = now;
}
/// floor per token went from `last` (floor, supply) to now without dropping, `last` moves on
fn floor_held_up(e: &Env, last: &mut (u64, u64)) {
    let now = (e.curve().tail.rewards.held, e.mint_account().supply);
    assert!(now.0 as u128 * last.1 as u128 >= last.0 as u128 * now.1 as u128, "floor per token dropped: {last:?} -> {now:?}");
    *last = now;
}
/// hash chain over a stake's payout records: [0] is the head the stake keeps, the last one is all zeros
fn chain(records: &[RingRecipient]) -> Vec<[u8; 32]> {
    let mut heads = vec![[0; 32]];
    for r in records.iter().rev() {
        heads.insert(0, link(r, &heads[0]).unwrap());
    }
    heads
}
fn records(from: u8, n: u8) -> Vec<RingRecipient> {
    (from..from + n).map(recipient).collect()
}
/// every .rs under `dir`, so the stale .so check sees new modules too
fn sources(dir: &str) -> Vec<std::path::PathBuf> {
    let (mut found, mut dirs) = (vec![], vec![std::path::PathBuf::from(dir)]);
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }
    found
}

/// owner_utxo_hash is n repeated, so the mock logs deposits to it as owner(n)
fn recipient(n: u8) -> RingRecipient {
    RingRecipient { view_tag: [n ^ 0xa5; 32], owner_utxo_hash: [n; 32], ring_data_hash: [7; 32], tx_viewing_pk: [2; 33], salt: [n; 16], ciphertext: vec![n; 24] }
}
fn owner(n: u8) -> Pubkey {
    Pubkey::new_from_array([n; 32])
}
/// (amount, owner) for every ring deposit the mock logged
fn deposits(m: &TransactionMetadata) -> Vec<(u64, Pubkey)> {
    m.logs
        .iter()
        .filter_map(|l| l.strip_prefix("Program log: ring deposit "))
        .map(|l| {
            let (amount, owner) = l.split_once(" for ").unwrap();
            (amount.parse().unwrap(), owner.parse().unwrap())
        })
        .collect()
}
fn events(m: &TransactionMetadata) -> Vec<Vec<u8>> {
    m.logs.iter().filter_map(|l| l.strip_prefix("Program data: ")).map(|l| STANDARD.decode(l).unwrap()).collect()
}
/// pool's encrypted output encoding: tag 1, body len, scheme, ciphertext.
/// schemes: 1/2 anonymous, 3 confidential (a note outside any ring shows its owner), 4 ring confidential
fn encrypted(scheme: u8) -> Vec<u8> {
    let mut d = vec![1, 9, 0, 0, 0, scheme];
    d.extend_from_slice(&[0x5a; 8]);
    d
}
/// what a member's ring transfer outputs: anon notes for the change and the recipient, plus an empty dummy
fn notes() -> Vec<Out> {
    vec![Out(false, Some(encrypted(2))), Out(true, Some(encrypted(1))), Out(false, None)]
}
/// like notes() but the recipient's note is outside the ring
fn leaving() -> Vec<Out> {
    vec![Out(false, Some(encrypted(2))), Out(true, Some(encrypted(3)))]
}
/// borsh of a RingRecipient, spelled out by hand so it also checks the program's layout
fn recipient_bytes(r: &RingRecipient) -> Vec<u8> {
    [&r.view_tag[..], &r.owner_utxo_hash, &r.ring_data_hash, &r.tx_viewing_pk, &r.salt, &(r.ciphertext.len() as u32).to_le_bytes(), &r.ciphertext].concat()
}
/// hash a trade's payment signs, built the same way as termsHash in ring.mjs
fn terms(side: &[u8], mint: &Pubkey, tree: &Pubkey, relay_fee: u64, to: &RingRecipient, refund: Option<&RingRecipient>) -> [u8; 32] {
    let refund = refund.map_or(vec![0], |r| [vec![1], recipient_bytes(r)].concat());
    solana_sha256_hasher::hash(&[side, mint.as_ref(), tree.as_ref(), &relay_fee.to_le_bytes(), &recipient_bytes(to), &refund].concat()).to_bytes()
}
fn stake_terms(mint: &Pubkey, relay_fee: u64, key: &Pubkey, head: &[u8; 32]) -> [u8; 32] {
    solana_sha256_hasher::hash(&[STAKE_TERMS, mint.as_ref(), &relay_fee.to_le_bytes(), key.as_ref(), head].concat()).to_bytes()
}
fn borrow_terms(mint: &Pubkey, tree: &Pubkey, relay_fee: u64, to: &RingRecipient, key: &Pubkey) -> [u8; 32] {
    solana_sha256_hasher::hash(&[BORROW_TERMS, mint.as_ref(), tree.as_ref(), &relay_fee.to_le_bytes(), &recipient_bytes(to), key.as_ref()].concat()).to_bytes()
}
fn repay_terms(mint: &Pubkey, key: &Pubkey) -> [u8; 32] {
    solana_sha256_hasher::hash(&[REPAY_TERMS, mint.as_ref(), key.as_ref()].concat()).to_bytes()
}
/// copies of `r` with one field tweaked in each
fn altered(r: &RingRecipient) -> Vec<RingRecipient> {
    let edits: [fn(&mut RingRecipient); 7] = [
        |r| r.view_tag[0] ^= 1,
        |r| r.owner_utxo_hash[31] ^= 1,
        |r| r.ring_data_hash[0] ^= 1,
        |r| r.tx_viewing_pk[32] ^= 1,
        |r| r.salt[15] ^= 1,
        |r| r.ciphertext[0] ^= 1,
        |r| r.ciphertext.push(0),
    ];
    edits
        .iter()
        .map(|edit| {
            let mut r = r.clone();
            edit(&mut r);
            r
        })
        .collect()
}
fn refused(r: Result<TransactionMetadata, String>, needle: &str) {
    match r {
        Ok(_) => panic!("expected a failure with {needle}"),
        Err(e) => assert!(e.contains(needle), "expected {needle}, got: {e}"),
    }
}

/// public legs of a ring transfer
enum Leg {
    /// (amount, to) SOL out of the ring
    Sol(u64, Pubkey),
    /// (amount, mint, to) tokens out of the ring
    Tokens(u64, Pubkey, Pubkey),
    /// (amount, mint, owner, from) tokens into the ring, owner signs
    TokensIn(u64, Pubkey, Pubkey, Pubkey),
}

/// transfer output: (owner tag is an account index?, data if any)
struct Out(bool, Option<Vec<u8>>);

/// ring transfer data + accounts, both in the pool's layout. `hash_at` is where the ring_data_hash option byte sits
#[derive(Clone)]
struct Payment {
    data: Vec<u8>,
    accounts: Vec<AccountMeta>,
    hash_at: usize,
}

impl Payment {
    /// sets ring_data_hash to `hash`. if there's no None at hash_at the payment is left alone
    fn signing(mut self, hash: [u8; 32]) -> Payment {
        if self.data.get(self.hash_at) == Some(&0) {
            self.data.splice(self.hash_at..=self.hash_at, std::iter::once(1).chain(hash));
        }
        self
    }
}

struct Env {
    svm: LiteSVM,
    authority: Keypair,
    relayer: Keypair,
    tree: Pubkey,
    pool_sol: Pubkey,
    mint: Pubkey,
    /// every coin made so far, check_books adds up their vaults
    mints: Vec<Pubkey>,
    /// relay fee for trades built from here on
    relay_fee: u64,
    /// relay fee for stakes and loans made from here on, paid out of the SOL the holder opens them with
    stake_fee: u64,
    /// SOL a new stake gets on top of rent + fee, kept for its refills. 0 = rent only
    stake_keeps: u64,
    /// every stake and loan address we sent SOL to, what they hold belongs to the holders
    stakes: Vec<Pubkey>,
    /// SOL gone from ring + vaults for good: creation costs, claimed platform fees, relay fees, exits
    out: u64,
    /// tokens burned per coin, by its boosts and hand ins
    burned: std::collections::HashMap<Pubkey, u64>,
    /// SOL the mock swap's pool started with, 0 = no pool. Pair trades move SOL in and out of it
    swap_sol: u64,
    /// every account that can hold the test USDC, check_usdc adds them up
    usdc_accounts: Vec<Pubkey>,
}

impl Env {
    /// loads the programs, makes `authority` the upgrade authority and `relayer` the config's relayer,
    /// puts RING_SOL in the ring and creates one coin
    fn new() -> Env {
        let mut svm = LiteSVM::new().with_log_bytes_limit(Some(100_000));
        let dir = env!("CARGO_MANIFEST_DIR");
        // devnet build goes to target/deploy-devnet so the two builds dont overwrite each other
        let curve_out = if cfg!(feature = "devnet") { "deploy-devnet" } else { "deploy" };
        for (id, name, out, src_dir) in [
            (rings_curve::ID, "rings_curve", curve_out, "src"),
            (POOL_PROGRAM, "mock_pool", "deploy", "../../tests/mock_pool/src"),
            (CALLER, "caller", "deploy", "../../tests/caller/src"),
            (SWAP, "mock_swap", "deploy", "../../tests/mock_swap/src"),
        ] {
            let so = format!("{dir}/../../target/{out}/{name}.so");
            let built = std::fs::metadata(&so).and_then(|m| m.modified()).unwrap_or_else(|_| panic!("build {so} first (README.md)"));
            for src in sources(&format!("{dir}/{src_dir}")) {
                let changed = std::fs::metadata(&src).and_then(|m| m.modified()).unwrap();
                assert!(built >= changed, "{name}.so is older than {}: build it again before testing", src.display());
            }
            svm.add_program(id, &std::fs::read(&so).unwrap()).unwrap();
        }
        // Metaplex token metadata as deployed on mainnet, dumped into tests/fixtures
        let mpl = format!("{dir}/tests/fixtures/mpl_token_metadata.so");
        svm.add_program(METADATA_PROGRAM, &std::fs::read(&mpl).unwrap()).unwrap();
        let mut clock = svm.get_sysvar::<anchor_lang::prelude::Clock>();
        clock.unix_timestamp = START;
        svm.set_sysvar(&clock);
        let authority = Keypair::new();
        // patch `authority` in as upgrade authority: programdata's Option<Pubkey> tag is byte 12, the key 13..45
        let mut acc = svm.get_account(&programdata()).unwrap();
        acc.data[12] = 1;
        acc.data[13..45].copy_from_slice(authority.pubkey().as_ref());
        svm.set_account(programdata(), acc).unwrap();
        let relayer = Keypair::new();
        for k in [&authority, &relayer] {
            svm.airdrop(&k.pubkey(), 10 * SOL).unwrap();
        }
        let pool_sol = Pubkey::new_unique();
        svm.set_account(pool_sol, Account { lamports: RING_SOL, data: vec![], owner: POOL_PROGRAM, executable: false, rent_epoch: 0 }).unwrap();
        let mut env = Env {
            svm,
            authority,
            relayer,
            tree: Pubkey::new_unique(),
            pool_sol,
            mint: Pubkey::default(),
            mints: vec![],
            relay_fee: 0,
            stake_fee: 10_000,
            stake_keeps: REFILL_SOL,
            stakes: vec![],
            out: 0,
            burned: std::collections::HashMap::new(),
            swap_sol: 0,
            usdc_accounts: vec![],
        };
        let a = env.authority.insecure_clone();
        env.ok(&[env.set_relayer_ix(&a.pubkey(), &a.pubkey(), env.relayer.pubkey())], &[&a]);
        env.mint = env.create("Ghost Ring", "GRING", "https://rings.run/c/1.json");
        env
    }

    /// relayer makes a coin paid out of ring SOL and has to break even exactly
    fn create(&mut self, name: &str, symbol: &str, uri: &str) -> Pubkey {
        self.create_launch(name, symbol, uri, Opening::default()).0
    }
    fn create_launch(&mut self, name: &str, symbol: &str, uri: &str, launch: impl Into<Launch>) -> (Pubkey, TransactionMetadata) {
        let launch = launch.into();
        // same mints every run, so the compute unit budgets see the same pdas
        let mint = Keypair::new_from_array([0x40 + self.mints.len() as u8; 32]);
        let p = self.launch_payment(&mint.pubkey(), &launch);
        let ixs = [self.launch_ix(&mint.pubkey(), name, symbol, uri, p, launch), self.open_ring_tokens_ix(&mint.pubkey())];
        let r = self.relayer.insecure_clone();
        let before = self.lamports(&r.pubkey());
        let m = self.ok(&ixs, &[&r, &mint]);
        assert_eq!(self.lamports(&r.pubkey()), before, "the relayer breaks even");
        self.book_coin(mint.pubkey());
        (mint.pubkey(), m)
    }
    /// a coin just made: its creation cost is gone for good, its vault counts in check_books
    fn book_coin(&mut self, mint: Pubkey) {
        self.out += self.creation_cost();
        self.mints.push(mint);
    }
    /// stakers coin whose trades open at `fee_bps` and fall to its own 1.5% by `seconds`
    fn opened(fee_bps: u16, seconds: u32) -> Env {
        let mut e = Env::new();
        e.mint = e.create_launch("Opening", "OPEN", "", Launch { opening: Opening { fee_bps, seconds }, ..holders() }).0;
        e
    }
    fn launched(launch: Launch) -> Env {
        let mut e = Env::new();
        e.mint = e.create_launch("Rewards", "RWD", "", launch).0;
        e
    }
    /// creation payment, also signing the creator key when the payee is a creator
    fn launch_payment(&self, mint: &Pubkey, launch: &Launch) -> Payment {
        let p = self.creation_payment(mint);
        match launch.payee.kind {
            CREATOR => p.signing(solana_sha256_hasher::hash(&[CREATE_TERMS, mint.as_ref(), launch.payee.key.as_ref()].concat()).to_bytes()),
            _ => p,
        }
    }
    /// what a create costs the relayer: rent for the mint, curve, both token accts and the metadata,
    /// plus Metaplex's fee and 2 sigs
    fn creation_cost(&self) -> u64 {
        let rent = |n| self.svm.minimum_balance_for_rent_exemption(n);
        rent(82) + rent(8 + Curve::INIT_SPACE) + 2 * rent(165) + rent(METADATA_LEN) + METADATA_FEE + 2 * SIG_FEE
    }
    /// pays creation_cost + the sol vault's rent
    fn creation_payment(&self, mint: &Pubkey) -> Payment {
        self.sol_payment_to(self.creation_cost() + self.vault_rent(), vault_of(mint))
    }
    fn create_ix(&self, mint: &Pubkey, name: &str, symbol: &str, uri: &str, p: Payment) -> Instruction {
        self.launch_ix(mint, name, symbol, uri, p, Opening::default())
    }
    fn create_accounts(&self, mint: &Pubkey) -> rings_curve::accounts::Create {
        rings_curve::accounts::Create {
            config: config(),
            relayer: self.relayer.pubkey(),
            mint: *mint,
            curve: curve_of(mint),
            sol_vault: vault_of(mint),
            token_vault: token_vault_of(mint),
            metadata: metadata_of(mint),
            token_program: SPL_TOKEN,
            associated_token_program: ATA_PROGRAM,
            token_metadata_program: METADATA_PROGRAM,
            system_program: Pubkey::default(),
            rent: RENT_SYSVAR,
            pool_program: POOL_PROGRAM,
        }
    }
    fn launch_ix(&self, mint: &Pubkey, name: &str, symbol: &str, uri: &str, p: Payment, launch: impl Into<Launch>) -> Instruction {
        let mut metas = self.create_accounts(mint).to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::Create { name: name.into(), symbol: symbol.into(), uri: uri.into(), payment: p.data, launch: launch.into() }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// create_and_buy with `p` passed through as is
    fn create_and_buy_ix(&self, mint: &Pubkey, buy: u64, to: RingRecipient, p: Payment, launch: impl Into<Launch>) -> Instruction {
        let launch = launch.into();
        let mut metas = rings_curve::accounts::CreateAndBuy {
            create: self.create_accounts(mint),
            protocol_config: PROTOCOL_CONFIG,
            asset_counter: asset_counter(),
            registry: registry_of(mint),
            pool_tokens: ring_tokens(mint),
            tree: self.tree,
            ring_config: RING_CONFIG,
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::CreateAndBuy { name: "First".into(), symbol: "FIRST".into(), uri: String::new(), buy, to, spl_bump: 255, payment: p.data, launch }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// pays for the create + a first buy of `buy`, signed over `buy` and `to`
    fn first_buy_payment(&self, mint: &Pubkey, buy: u64, to: &RingRecipient) -> Payment {
        self.first_buy_payment_for(mint, buy, to, None)
    }
    /// same, optionally signing a creator key too
    fn first_buy_payment_for(&self, mint: &Pubkey, buy: u64, to: &RingRecipient, key: Option<Pubkey>) -> Payment {
        let p = self.sol_payment_to(self.creation_cost() + self.vault_rent() + buy, vault_of(mint));
        let hash = match key {
            None => terms(CREATE_BUY_TERMS, mint, &self.tree, buy, to, None),
            Some(key) => {
                let t = [CREATE_BUY_TERMS, mint.as_ref(), self.tree.as_ref(), &buy.to_le_bytes(), &recipient_bytes(to), &[0], key.as_ref()].concat();
                solana_sha256_hasher::hash(&t).to_bytes()
            }
        };
        p.signing(hash)
    }
    /// create w/ a first buy of `buy` for recipient(1), which becomes the current coin. Relayer has to break even
    fn create_buying(&mut self, buy: u64, launch: impl Into<Launch>) -> TransactionMetadata {
        let launch = launch.into();
        // fixed like create_launch's: a random mint's pda searches could take it past 200k
        let (r, mint) = (self.relayer.insecure_clone(), Keypair::new_from_array([0x40 + self.mints.len() as u8; 32]));
        let key = (launch.payee.kind == CREATOR).then_some(launch.payee.key);
        let ix = self.create_and_buy_ix(&mint.pubkey(), buy, recipient(1), self.first_buy_payment_for(&mint.pubkey(), buy, &recipient(1), key), launch);
        let before = self.lamports(&r.pubkey());
        let m = self.ok(&[ix], &[&r, &mint]);
        assert_eq!(self.lamports(&r.pubkey()), before, "the relayer breaks even");
        self.book_coin(mint.pubkey());
        self.mint = mint.pubkey();
        m
    }
    /// `ix` gets a fresh mint and has to fail with `needle`
    fn create_buying_fails(&mut self, ix: impl Fn(&Env, &Pubkey) -> Instruction, needle: &str) {
        let (r, mint) = (self.relayer.insecure_clone(), Keypair::new());
        let ix = ix(self, &mint.pubkey());
        self.fails(&[ix], &[&r, &mint], needle);
    }
    /// pool's create SPL interface for a new mint, opens the ring's token acct for it
    fn open_ring_tokens_ix(&self, mint: &Pubkey) -> Instruction {
        let metas = vec![
            AccountMeta::new(self.relayer.pubkey(), true),
            AccountMeta::new_readonly(PROTOCOL_CONFIG, false),
            AccountMeta::new(asset_counter(), false),
            AccountMeta::new(registry_of(mint), false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new(ring_tokens(mint), false),
            AccountMeta::new_readonly(Pubkey::default(), false),
            AccountMeta::new_readonly(SPL_TOKEN, false),
        ];
        Instruction::new_with_bytes(POOL_PROGRAM, &[CREATE_SPL_INTERFACE], metas)
    }
    fn set_relayer_ix(&self, payer: &Pubkey, authority: &Pubkey, relayer: Pubkey) -> Instruction {
        Instruction::new_with_bytes(
            rings_curve::ID,
            &rings_curve::instruction::SetRelayer { relayer }.data(),
            rings_curve::accounts::SetRelayer { payer: *payer, authority: *authority, program: rings_curve::ID, program_data: programdata(), config: config(), system_program: Pubkey::default() }
                .to_account_metas(None),
        )
    }
    fn set_relayers_ix(&self, payer: &Pubkey, authority: &Pubkey, relayers: Vec<Pubkey>) -> Instruction {
        Instruction::new_with_bytes(
            rings_curve::ID,
            &rings_curve::instruction::SetRelayers { relayers }.data(),
            rings_curve::accounts::SetRelayers { payer: *payer, authority: *authority, program: rings_curve::ID, program_data: programdata(), config: config(), system_program: Pubkey::default() }
                .to_account_metas(None),
        )
    }
    /// the upgrade authority lists `keys` next to the config's relayer
    fn list_relayers(&mut self, keys: &[Pubkey]) -> TransactionMetadata {
        let a = self.authority.insecure_clone();
        self.ok(&[self.set_relayers_ix(&a.pubkey(), &a.pubkey(), keys.to_vec())], &[&a])
    }
    /// a funded relayer of someone else's, listed and sending from here on. Returns ours
    fn relay_as_listed(&mut self) -> Keypair {
        let other = Keypair::new();
        self.svm.airdrop(&other.pubkey(), 10 * SOL).unwrap();
        self.list_relayers(&[other.pubkey()]);
        std::mem::replace(&mut self.relayer, other)
    }
    fn config_account(&self) -> Config {
        Config::try_deserialize(&mut self.svm.get_account(&config()).unwrap().data.as_slice()).unwrap()
    }
    fn init_ring_ix(&self, payer: &Pubkey, authority: &Pubkey) -> Instruction {
        Instruction::new_with_bytes(
            rings_curve::ID,
            &rings_curve::instruction::InitRing {}.data(),
            rings_curve::accounts::InitRing {
                payer: *payer,
                authority: *authority,
                program: rings_curve::ID,
                program_data: programdata(),
                protocol_config: PROTOCOL_CONFIG,
                ring_config: RING_CONFIG,
                pool_program: POOL_PROGRAM,
                system_program: Pubkey::default(),
            }
            .to_account_metas(None),
        )
    }
    /// fake initialized token acct for `owner` at its ata address, written straight into the svm
    fn token_account(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let adress = ata(owner, mint);
        self.token_account_at(adress, owner, mint, amount);
        adress
    }
    /// same at any address. wSOL ones hold the amount as lamports on top of rent, like the token program wants
    fn token_account_at(&mut self, adress: Pubkey, owner: &Pubkey, mint: &Pubkey, amount: u64) {
        let mut data = vec![0u8; 165];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(owner.as_ref());
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data[108] = 1;
        let mut lamports = self.svm.minimum_balance_for_rent_exemption(165);
        if *mint == spl_token::native_mint::ID {
            data[109] = 1;
            data[113..121].copy_from_slice(&lamports.to_le_bytes());
            lamports += amount;
        }
        self.svm.set_account(adress, Account { lamports, data, owner: SPL_TOKEN, executable: false, rent_epoch: 0 }).unwrap();
    }

    /// relayer-paid ring transfer w/ `legs` and `outs`, laid out like the pool's as far as anything here reads it
    fn transfer(&self, legs: &[Leg], outs: &[Out]) -> Payment {
        let mut data = vec![RING_TRANSACT];
        data.extend_from_slice(&[0; 8 + 33 + 16]);
        data.push(legs.len() as u8);
        let mut accounts = vec![
            AccountMeta::new(self.relayer.pubkey(), true),
            AccountMeta::new(self.tree, false),
            AccountMeta::new_readonly(POOL_PROGRAM, false),
            AccountMeta::new_readonly(Pubkey::default(), false),
            AccountMeta::new_readonly(RING_CONFIG, false),
        ];
        for leg in legs {
            match *leg {
                Leg::Sol(amount, to) => {
                    data.push(1);
                    data.extend_from_slice(&amount.to_le_bytes());
                    accounts.extend([AccountMeta::new(self.pool_sol, false), AccountMeta::new(to, false)]);
                }
                Leg::Tokens(amount, mint, to) => {
                    data.push(3);
                    data.extend_from_slice(&amount.to_le_bytes());
                    data.push(255);
                    accounts.extend([
                        AccountMeta::new_readonly(ring_auth(), false),
                        AccountMeta::new_readonly(mint, false),
                        AccountMeta::new(ring_tokens(&mint), false),
                        AccountMeta::new(to, false),
                        AccountMeta::new_readonly(SPL_TOKEN, false),
                    ]);
                }
                Leg::TokensIn(amount, mint, owner, from) => {
                    data.push(2);
                    data.extend_from_slice(&amount.to_le_bytes());
                    data.push(255);
                    accounts.extend([
                        AccountMeta::new_readonly(mint, false),
                        AccountMeta::new(ring_tokens(&mint), false),
                        AccountMeta::new_readonly(owner, true),
                        AccountMeta::new(from, false),
                        AccountMeta::new_readonly(SPL_TOKEN, false),
                    ]);
                }
            }
        }
        data.extend_from_slice(&[0, 0]);
        let hash_at = data.len() - 1;
        data.push(outs.len() as u8);
        for Out(by_account, out) in outs {
            data.extend_from_slice(&[9; 32]);
            if *by_account {
                data.extend_from_slice(&[1, 0]);
            } else {
                data.push(0);
                data.extend_from_slice(&[4; 32]);
            }
            match out {
                Some(out) => {
                    data.push(1);
                    data.extend_from_slice(&(out.len() as u16).to_le_bytes());
                    data.extend_from_slice(out);
                }
                None => data.push(0),
            }
        }
        // messages, private tx hash, circuit, proof, inputs. none of it is read here
        data.extend_from_slice(&[0; 16]);
        Payment { data, accounts, hash_at }
    }
    fn sol_payment_to(&self, lamports: u64, to: Pubkey) -> Payment {
        self.transfer(&[Leg::Sol(lamports, to)], &notes())
    }
    fn sol_payment(&self, lamports: u64) -> Payment {
        self.sol_payment_to(lamports, vault_of(&self.mint))
    }
    fn token_payment(&self, tokens: u64) -> Payment {
        self.transfer(&[Leg::Tokens(tokens, self.mint, token_vault_of(&self.mint))], &notes())
    }
    fn trade_metas(&self, payment: Vec<AccountMeta>) -> Vec<AccountMeta> {
        let mut metas = self.trade_accounts().to_account_metas(None);
        metas.extend(payment);
        metas
    }
    fn trade_accounts(&self) -> rings_curve::accounts::TradeRing {
        rings_curve::accounts::TradeRing {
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
        }
    }
    /// buy paid with `p`, signs the buy terms into it
    fn buy_with(&self, p: Payment, min_tokens_out: u64, to: RingRecipient, refund: Option<RingRecipient>) -> Instruction {
        let hash = terms(BUY_TERMS, &self.mint, &self.tree, self.relay_fee, &to, refund.as_ref());
        self.buy_as_is(p.signing(hash), min_tokens_out, to, refund)
    }
    fn sell_with(&self, p: Payment, min_sol_out: u64, to: RingRecipient) -> Instruction {
        let hash = terms(SELL_TERMS, &self.mint, &self.tree, self.relay_fee, &to, None);
        self.sell_as_is(p.signing(hash), min_sol_out, to)
    }
    /// `p` goes in as is, whatever it signs
    fn buy_as_is(&self, p: Payment, min_tokens_out: u64, to: RingRecipient, refund: Option<RingRecipient>) -> Instruction {
        let data = rings_curve::instruction::Buy { min_tokens_out, to, refund, spl_bump: 255, relay_fee: self.relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, self.trade_metas(p.accounts))
    }
    fn sell_as_is(&self, p: Payment, min_sol_out: u64, to: RingRecipient) -> Instruction {
        let data = rings_curve::instruction::Sell { min_sol_out, to, relay_fee: self.relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, self.trade_metas(p.accounts))
    }
    fn buy_ix(&self, lamports: u64, min_tokens_out: u64, to: RingRecipient, refund: Option<RingRecipient>) -> Instruction {
        self.buy_with(self.sol_payment(lamports), min_tokens_out, to, refund)
    }
    fn sell_ix(&self, tokens: u64, min_sol_out: u64, to: RingRecipient) -> Instruction {
        self.sell_with(self.token_payment(tokens), min_sol_out, to)
    }
    fn hand_in_with(&self, p: Payment, min_sol_out: u64, to: RingRecipient) -> Instruction {
        let hash = terms(HAND_IN_TERMS, &self.mint, &self.tree, self.relay_fee, &to, None);
        self.hand_in_as_is(p.signing(hash), min_sol_out, to)
    }
    fn hand_in_as_is(&self, p: Payment, min_sol_out: u64, to: RingRecipient) -> Instruction {
        let mut metas = rings_curve::accounts::HandIn {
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
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::HandIn { min_sol_out, to, relay_fee: self.relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    fn hand_in_ix(&self, tokens: u64, min_sol_out: u64, to: RingRecipient) -> Instruction {
        self.hand_in_with(self.token_payment(tokens), min_sol_out, to)
    }
    /// hands `tokens` in for recipient(5), checked against math::hand_in: SOL out of the floor alone, tokens burned,
    /// nothing else on the coin moves. Returns what went into the ring
    fn hand_in_ok(&mut self, tokens: u64) -> u64 {
        let (c, supply, ring) = (self.curve(), self.mint_account().supply, self.ring_tokens());
        let sol = math::hand_in(c.tail.rewards.held, supply, tokens).unwrap();
        let out = sol - self.relay_fee;
        let r = self.relayer.pubkey();
        let relayer_before = self.lamports(&r);
        let m = self.relay_ok(self.hand_in_ix(tokens, out, recipient(5)));
        assert_eq!(deposits(&m), vec![(out, owner(5))]);
        let (after, was) = (self.curve(), c.tail.rewards);
        assert_eq!((after.tail.rewards.held, after.tail.rewards.paid, after.tail.rewards.claims), (was.held - sol, was.paid + out, was.claims + 1));
        assert_eq!((after.reserves(), after.fees_owed, after.trades, after.tail.opening), (c.reserves(), c.fees_owed, c.trades, c.tail.opening));
        assert_eq!((self.mint_account().supply, self.ring_tokens()), (supply - tokens, ring - tokens));
        assert_eq!(self.lamports(&r), relayer_before + self.relay_fee - SIG_FEE);
        let ev = HandedIn { mint: self.mint, tokens, sol: out, fee: self.relay_fee, floor: was.held - sol, supply: supply - tokens, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        *self.burned.entry(self.mint).or_default() += tokens;
        self.out += self.relay_fee;
        self.check_books();
        out
    }
    fn exit_with(&self, to: Pubkey, p: Payment, relay_fee: u64) -> Instruction {
        let mut metas = rings_curve::accounts::ExitRing { relayer: self.relayer.pubkey(), to, exit_vault: exit_vault_of(&to), pool_program: POOL_PROGRAM, system_program: Pubkey::default() }
            .to_account_metas(None);
        metas.extend(p.accounts);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::Exit { relay_fee, payment: p.data }.data(), metas)
    }
    /// exit of `lamports` to `to`, paid into its exit vault so the proof names `to`
    fn exit_ix(&self, to: Pubkey, lamports: u64, relay_fee: u64) -> Instruction {
        self.exit_with(to, self.sol_payment_to(lamports, exit_vault_of(&to)), relay_fee)
    }
    fn boost_ix(&self) -> Instruction {
        let accounts = rings_curve::accounts::BoostPool { curve: curve_of(&self.mint), mint: self.mint, token_vault: token_vault_of(&self.mint), token_program: SPL_TOKEN };
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::Boost {}.data(), accounts.to_account_metas(None))
    }
    fn claim_ix(&self, authority: &Pubkey, to: &Pubkey) -> Instruction {
        Instruction::new_with_bytes(
            rings_curve::ID,
            &rings_curve::instruction::ClaimFees {}.data(),
            rings_curve::accounts::ClaimFees {
                authority: *authority,
                program: rings_curve::ID,
                program_data: programdata(),
                curve: curve_of(&self.mint),
                sol_vault: vault_of(&self.mint),
                to: *to,
                system_program: Pubkey::default(),
            }
            .to_account_metas(None),
        )
    }
    #[cfg(feature = "devnet")]
    fn close_ix(&self, authority: &Pubkey, mint: &Pubkey, to: &Pubkey) -> Instruction {
        Instruction::new_with_bytes(
            rings_curve::ID,
            &rings_curve::instruction::CloseCurve {}.data(),
            rings_curve::accounts::CloseCurve {
                authority: *authority,
                program: rings_curve::ID,
                program_data: programdata(),
                mint: *mint,
                curve: curve_of(mint),
                sol_vault: vault_of(mint),
                token_vault: token_vault_of(mint),
                to: *to,
                token_program: SPL_TOKEN,
                system_program: Pubkey::default(),
            }
            .to_account_metas(None),
        )
    }

    fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<TransactionMetadata, String> {
        self.svm.expire_blockhash();
        let msg = Message::new_with_blockhash(ixs, Some(&signers[0].pubkey()), &self.svm.latest_blockhash());
        let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(msg), signers).unwrap();
        self.svm.send_transaction(tx).map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }
    fn ok(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> TransactionMetadata {
        self.send(ixs, signers).unwrap_or_else(|e| panic!("transaction failed: {e}"))
    }
    fn fails(&mut self, ixs: &[Instruction], signers: &[&Keypair], needle: &str) {
        refused(self.send(ixs, signers), needle)
    }
    /// relayer as the only signer and fee payer, like every trade
    fn relay(&mut self, ix: Instruction) -> Result<TransactionMetadata, String> {
        let r = self.relayer.insecure_clone();
        self.send(&[ix], &[&r])
    }
    fn relay_ok(&mut self, ix: Instruction) -> TransactionMetadata {
        self.relay(ix).unwrap_or_else(|e| panic!("transaction failed: {e}"))
    }
    fn relay_fails(&mut self, ix: Instruction, needle: &str) {
        refused(self.relay(ix), needle)
    }
    /// relay_ok that also books the relay fee into `out`
    fn trade_ok(&mut self, ix: Instruction) -> TransactionMetadata {
        let m = self.relay_ok(ix);
        self.out += self.relay_fee;
        m
    }
    fn after_bonding(&mut self, secs: u64) {
        self.clock(self.curve().bonded_at + secs as i64);
    }
    fn after_creation(&mut self, secs: i64) {
        self.clock(self.curve().created_at + secs);
    }
    fn clock(&mut self, time: i64) {
        let mut clock = self.svm.get_sysvar::<anchor_lang::prelude::Clock>();
        clock.unix_timestamp = time;
        self.svm.set_sysvar(&clock);
    }
    /// buys `sol` and checks it paid exactly fee_bps (rewards part split out)
    fn buy_paying(&mut self, sol: u64, fee_bps: u16) -> u64 {
        let c = self.curve();
        let q = math::buy(&math::Reserves { fee_bps, ..c.reserves() }, sol).unwrap();
        assert_eq!(q.fee, (q.sol_in as u128 * fee_bps as u128).div_ceil(10_000) as u64);
        let m = self.relay_ok(self.buy_ix(sol, q.tokens_out, recipient(1), Some(recipient(2))));
        assert_eq!(deposits(&m)[0], (q.tokens_out, owner(1)));
        self.paid_fee(&c, q.fee, fee_bps, &m);
        assert_eq!(self.curve().sol_reserve, c.sol_reserve + q.net);
        self.check_books();
        q.tokens_out
    }
    /// sells `tokens`, checks it paid exactly fee_bps of the gross taken out of the reserve
    fn sell_paying(&mut self, tokens: u64, fee_bps: u16) {
        let c = self.curve();
        let s = math::sell(&math::Reserves { fee_bps, ..c.reserves() }, tokens).unwrap();
        assert_eq!(s.fee, (s.gross as u128 * fee_bps as u128).div_ceil(10_000) as u64);
        let m = self.relay_ok(self.sell_ix(tokens, s.sol_out, recipient(3)));
        assert_eq!(deposits(&m), vec![(s.sol_out, owner(3))]);
        self.paid_fee(&c, s.fee, fee_bps, &m);
        assert_eq!(self.curve().sol_reserve, c.sol_reserve - s.gross);
        self.check_books();
    }
    /// fee taken since `c`: the platform part to fees_owed, the rewards' 0.7% of the trade (if it has rewards)
    /// to rewards.held and the TradeEvent
    fn paid_fee(&self, c: &Curve, fee: u64, fee_bps: u16, m: &TransactionMetadata) {
        let reward = if c.tail.rewards.kind == NO_REWARDS { 0 } else { math::rewards_part(fee, fee_bps) };
        let after = self.curve();
        assert_eq!((after.fees_owed, after.tail.rewards.held, after.fee_bps), (c.fees_owed + fee - reward, c.tail.rewards.held + reward, c.fee_bps));
        let trade = events(m).into_iter().find(|e| e.starts_with(TradeEvent::DISCRIMINATOR)).unwrap();
        assert_eq!(&trade[trade.len() - 8..], &reward.to_le_bytes());
    }
    fn sell_at_own_fee(&mut self, tokens: u64) {
        let fee = self.curve().fee_bps;
        self.sell_paying(tokens, fee)
    }
    /// boost from `who` at `secs`, checked against math::boost (pair coins: their own boost). Burns, moves no SOL
    fn boost_ok(&mut self, who: &Keypair, secs: u64) -> math::Boost {
        self.after_bonding(secs);
        let (c, supply) = (self.curve(), self.mint_account().supply);
        let mut r = c.reserves();
        let b = math::boost_of(&r, supply, secs, c.boost_total()).unwrap().unwrap();
        r.apply_boost(&b).unwrap();
        let vault = self.lamports(&vault_of(&self.mint));
        self.ok(&[self.boost_ix()], &[who]);
        let after = self.curve();
        assert_eq!(after.reserves(), r);
        assert_eq!((after.fees_owed, after.trades, after.bonded_at), (c.fees_owed + b.rest, c.trades, c.bonded_at));
        assert_eq!(self.mint_account().supply, supply - b.burned);
        assert_eq!(self.lamports(&vault_of(&self.mint)), vault);
        *self.burned.entry(self.mint).or_default() += b.burned;
        self.check_books();
        b
    }
    fn create_fails(&mut self, p: Payment, needle: &str) {
        let (r, mint) = (self.relayer.insecure_clone(), Keypair::new());
        let ix = self.create_ix(&mint.pubkey(), "Refused", "NO", "", p);
        self.fails(&[ix], &[&r, &mint], needle);
    }

    fn curve(&self) -> Curve {
        Curve::try_deserialize(&mut self.svm.get_account(&curve_of(&self.mint)).unwrap().data.as_slice()).unwrap()
    }
    fn mint_account(&self) -> Mint {
        Mint::try_deserialize(&mut self.svm.get_account(&self.mint).unwrap().data.as_slice()).unwrap()
    }
    fn lamports(&self, k: &Pubkey) -> u64 {
        self.svm.get_account(k).map(|a| a.lamports).unwrap_or(0)
    }
    fn tokens(&self, account: &Pubkey) -> u64 {
        TokenAccount::try_deserialize(&mut self.svm.get_account(account).unwrap().data.as_slice()).unwrap().amount
    }
    fn ring_sol(&self) -> u64 {
        self.lamports(&self.pool_sol)
    }
    fn ring_tokens(&self) -> u64 {
        self.tokens(&ring_tokens(&self.mint))
    }
    fn vault_rent(&self) -> u64 {
        self.svm.minimum_balance_for_rent_exemption(0)
    }
    /// vault = rent + reserve + unclaimed fees + unpaid rewards (pair coins: their pair vault holds those, the SOL
    /// vault just rent), every token is in the curve, staked, in the ring or burned, SOL only moves between ring,
    /// vaults, stakes and the swap's pool (or out), and once bonded the reserve covers all ring tokens
    fn check_books(&self) {
        let c = self.curve();
        let vault = self.lamports(&vault_of(&self.mint));
        let owed = c.sol_reserve + c.fees_owed + c.tail.rewards.held;
        if c.paired() {
            assert_eq!((vault, self.tokens(&ata(&curve_of(&self.mint), &c.tail.pair.mint))), (self.vault_rent(), owed));
            self.check_usdc();
        } else {
            assert_eq!(vault, self.vault_rent() + owed);
        }
        let vaults: u64 = self.mints.iter().map(|m| self.lamports(&vault_of(m))).sum();
        let stakes: u64 = self.stakes.iter().map(|s| self.lamports(s)).sum();
        let swap = if self.swap_sol > 0 { self.lamports(&pair::swap_vault(&spl_token::native_mint::ID)) } else { 0 };
        assert_eq!(self.ring_sol() + vaults + stakes + self.out + swap, RING_SOL + self.swap_sol);
        let held = if c.bonded { c.pool_tokens } else { math::TOTAL_SUPPLY - c.curve_tokens + c.tokens_for_sale };
        let in_curve = self.tokens(&token_vault_of(&self.mint));
        assert_eq!(in_curve, held + c.tail.rewards.staked);
        let supply = self.mint_account().supply;
        assert_eq!(supply, math::TOTAL_SUPPLY - self.burned.get(&self.mint).copied().unwrap_or(0));
        assert_eq!(in_curve + self.ring_tokens(), supply);
        if c.bonded {
            let r = c.reserves();
            assert!(r.base_sol as u128 <= r.x() * r.y() / supply as u128);
        }
    }

    // rewards / staking

    fn stake_account(&self, key: &Pubkey) -> Stake {
        Stake::try_deserialize(&mut self.svm.get_account(&stake_of(&self.mint, key)).unwrap().data.as_slice()).unwrap()
    }
    fn stake_rent(&self) -> u64 {
        self.svm.minimum_balance_for_rent_exemption(8 + Stake::INIT_SPACE)
    }
    /// stake lamports over rent
    fn stake_spare(&self, key: &Pubkey) -> u64 {
        self.lamports(&stake_of(&self.mint, key)) - self.stake_rent()
    }
    /// ring SOL to key's stake pda by an exit, the way a holder funds it ahead of the stake
    fn fund_stake(&mut self, key: &Pubkey, lamports: u64) {
        let at = stake_of(&self.mint, key);
        self.relay_ok(self.exit_ix(at, lamports, 0));
        if !self.stakes.contains(&at) {
            self.stakes.push(at);
        }
    }
    /// `p` goes in as is, sign it yourself
    fn stake_as_is(&self, p: Payment, key: &Pubkey, head: [u8; 32]) -> Instruction {
        let mut metas = rings_curve::accounts::StakeRing {
            curve: curve_of(&self.mint),
            mint: self.mint,
            token_vault: token_vault_of(&self.mint),
            stake: stake_of(&self.mint, key),
            key: *key,
            pool_program: POOL_PROGRAM,
            token_program: SPL_TOKEN,
            system_program: Pubkey::default(),
            config: config(),
            relayer: self.relayer.pubkey(),
        }
        .to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::Stake { head, relay_fee: self.stake_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    fn stake_ix(&self, tokens: u64, key: &Pubkey, head: [u8; 32]) -> Instruction {
        let p = self.token_payment(tokens).signing(stake_terms(&self.mint, self.stake_fee, key, &head));
        self.stake_as_is(p, key, head)
    }
    /// stakes `tokens` w/ payouts to `records`, opened on ring SOL (rent + stake_keeps + fee).
    /// Relayer gets the fee and puts up nothing
    fn stake_ok(&mut self, tokens: u64, key: &Keypair, records: &[RingRecipient]) -> TransactionMetadata {
        let k = key.pubkey();
        self.fund_stake(&k, self.stake_rent() + self.stake_keeps + self.stake_fee);
        let (c, ring) = (self.curve(), self.ring_tokens());
        let r = self.relayer.pubkey();
        let relayer_before = self.lamports(&r);
        let m = self.keyed(self.stake_ix(tokens, &k, chain(records)[0]), key).unwrap_or_else(|e| panic!("transaction failed: {e}"));
        let (s, after) = (self.stake_account(&k), self.curve().tail.rewards);
        assert_eq!((s.mint, s.key, s.tokens, s.owed, s.fee_due, s.payouts, s.head), (self.mint, k, tokens, 0, 0, 0, chain(records)[0]));
        assert_eq!((s.acc, s.created_at, s.paid_window), (after.acc, self.now(), 0));
        assert_eq!((after.staked, after.stakes, self.ring_tokens()), (c.tail.rewards.staked + tokens, c.tail.rewards.stakes + 1, ring - tokens));
        assert_eq!(self.stake_spare(&k), self.stake_keeps);
        assert_eq!(self.lamports(&r), relayer_before + self.stake_fee - 2 * SIG_FEE);
        assert_eq!(events(&m), vec![StakeEvent { mint: self.mint, key: k, tokens, staked: after.staked, time: self.now() }.data()]);
        self.out += self.stake_fee;
        self.check_books();
        m
    }
    fn payout_ix(&self, key: &Pubkey, record: RingRecipient, next: [u8; 32], relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::PayoutRing {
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
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::Payout { record, next, relay_fee }.data(), metas)
    }
    /// next payout, to records[i] with `fee` to the relayer. returns what it sent
    fn payout_ok(&mut self, key: &Pubkey, records: &[RingRecipient], i: usize, fee: u64) -> u64 {
        let heads = chain(records);
        let (s, held, expected) = (self.stake_account(key), self.curve().tail.rewards.held, self.owed_now(key));
        let spare = self.stake_spare(key);
        let m = self.relay_ok(self.payout_ix(key, records[i].clone(), heads[i + 1], fee));
        let after = self.stake_account(key);
        let owed = held - self.curve().tail.rewards.held;
        assert_eq!(owed, expected);
        // what it keeps back towards REFILL_SOL: one refill's worth at most, never more than the payout sends
        let kept = self.stake_spare(key) - spare;
        let amount = owed - fee - s.fee_due - kept;
        assert!(kept == REFILL_SOL.saturating_sub(spare).min(MAX_PAYOUT_FEE) || kept == (owed - fee - s.fee_due) / 2, "{kept} {spare} {owed}");
        assert!(kept <= amount);
        assert_eq!(deposits(&m), vec![(amount, Pubkey::new_from_array(records[i].owner_utxo_hash))]);
        assert_eq!((after.owed, after.fee_due, after.head, after.payouts, after.paid), (0, 0, heads[i + 1], s.payouts + 1, s.paid + amount));
        let logged = events(&m);
        assert_eq!(logged, vec![PayoutEvent { mint: self.mint, key: *key, index: s.payouts, amount, fee: fee + s.fee_due, time: self.now() }.data()]);
        self.out += fee + s.fee_due;
        self.check_books();
        amount
    }
    fn refill_ix(&self, key: &Pubkey, head: [u8; 32], relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::Refill { stake: stake_of(&self.mint, key), key: *key, config: config(), relayer: self.relayer.pubkey() }.to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::Refill { head, relay_fee }.data(), metas)
    }
    /// new records, `fee` to the relayer right away out of the stake's spare SOL, whatever's short is owed
    fn refill_ok(&mut self, key: &Keypair, records: &[RingRecipient], fee: u64) -> TransactionMetadata {
        let (k, r) = (key.pubkey(), self.relayer.insecure_clone());
        let (s, spare, relayer_before) = (self.stake_account(&k), self.stake_spare(&k), self.lamports(&r.pubkey()));
        let head = chain(records)[0];
        let m = self.ok(&[self.refill_ix(&k, head, fee)], &[&r, key]);
        let (after, paid) = (self.stake_account(&k), fee.min(spare));
        assert_eq!((after.head, after.fee_due), (head, s.fee_due + fee - paid));
        assert_eq!((after.tokens, after.acc, after.owed, after.payouts, after.paid), (s.tokens, s.acc, s.owed, s.payouts, s.paid));
        assert_eq!(self.stake_spare(&k), spare - paid);
        assert_eq!(self.lamports(&r.pubkey()), relayer_before + paid - 2 * SIG_FEE);
        assert_eq!(events(&m), vec![Refilled { mint: self.mint, key: k, fee }.data()]);
        self.out += paid;
        self.check_books();
        m
    }
    fn unstake_ix(&self, key: &Pubkey, relayer: &Pubkey, relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::Unstake {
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
        }
        .to_account_metas(None);
        let data = rings_curve::instruction::Unstake { tokens_to: recipient(40), sol_to: recipient(41), spl_bump: 255, relay_fee }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// unstake signed by `key`, sent by `by` for `relay_fee`: tokens back into the ring for recipient(40), earnings +
    /// the stake's SOL minus fee_due and the relay fee to recipient(41). Returns the SOL sent
    fn unstake_ok(&mut self, key: &Keypair, by: &Keypair, relay_fee: u64) -> u64 {
        let (s, c, expected) = (self.stake_account(&key.pubkey()), self.curve(), self.owed_now(&key.pubkey()));
        let at = stake_of(&self.mint, &key.pubkey());
        let opened = self.lamports(&at);
        let r = self.relayer.pubkey();
        let (relayer_before, by_before) = (self.lamports(&r), self.lamports(&by.pubkey()));
        let m = self.ok(&[self.unstake_ix(&key.pubkey(), &by.pubkey(), relay_fee)], &[by, key]);
        let after = self.curve();
        let owed = c.tail.rewards.held - after.tail.rewards.held;
        assert_eq!(owed, expected);
        let fees = s.fee_due + relay_fee;
        let amount = owed + opened - fees;
        assert_eq!(deposits(&m), vec![(s.tokens, owner(40)), (amount, owner(41))]);
        assert!(self.svm.get_account(&at).is_none_or(|a| a.lamports == 0 && a.data.is_empty()));
        if by.pubkey() == r {
            assert_eq!(self.lamports(&r), relayer_before + fees - 2 * SIG_FEE);
        } else {
            assert_eq!(self.lamports(&r), relayer_before + s.fee_due);
            assert_eq!(self.lamports(&by.pubkey()), by_before + relay_fee - 2 * SIG_FEE);
        }
        assert_eq!((after.tail.rewards.staked, after.tail.rewards.stakes), (c.tail.rewards.staked - s.tokens, c.tail.rewards.stakes - 1));
        assert_eq!(after.tail.rewards.paid, c.tail.rewards.paid + owed.saturating_sub(fees));
        let logged = events(&m);
        let ev = UnstakeEvent { mint: self.mint, key: key.pubkey(), tokens: s.tokens, amount, fee: fees, staked: after.tail.rewards.staked, time: self.now() };
        assert_eq!(logged, vec![ev.data()]);
        self.out += fees;
        self.check_books();
        amount
    }
    fn claim_creator_ix(&self, key: &Pubkey, relayer: &Pubkey, to: RingRecipient, relay_fee: u64) -> Instruction {
        let metas = rings_curve::accounts::CreatorClaim {
            curve: curve_of(&self.mint),
            sol_vault: vault_of(&self.mint),
            key: *key,
            tree: self.tree,
            pool_sol: self.pool_sol,
            ring_config: RING_CONFIG,
            pool_program: POOL_PROGRAM,
            system_program: Pubkey::default(),
            relayer: *relayer,
        }
        .to_account_metas(None);
        Instruction::new_with_bytes(rings_curve::ID, &rings_curve::instruction::ClaimCreator { to, relay_fee }.data(), metas)
    }
    fn now(&self) -> i64 {
        self.svm.get_sysvar::<anchor_lang::prelude::Clock>().unix_timestamp
    }
    /// rewards stream brought up to the clock, i.e. what the next tx will see
    fn stream(&self) -> math::Stream {
        let r = self.curve().tail.rewards;
        let mut s = math::Stream { pot: r.pot, stream: r.stream, streamed: r.streamed, window_end: r.window_end, staked: r.staked, acc: r.acc };
        s.advance(self.now()).unwrap();
        s
    }
    /// earned and not paid out yet
    fn owed_now(&self, key: &Pubkey) -> u64 {
        let st = self.stake_account(key);
        st.owed + math::earned(st.acc, self.stream().acc, st.tokens)
    }
    /// `keys` = every stake the coin has. they can't be owed more than held minus what's still to stream
    fn check_stakes(&self, keys: &[Pubkey]) {
        let (held, s) = (self.curve().tail.rewards.held, self.stream());
        let tokens: u64 = keys.iter().map(|k| self.stake_account(k).tokens).sum();
        let owed: u64 = keys.iter().map(|k| self.owed_now(k)).sum();
        assert_eq!(tokens, s.staked);
        assert!(owed + s.pot + (s.stream - s.streamed) <= held, "{owed} {s:?} {held}");
    }

    // loans

    fn loan_account(&self, key: &Pubkey) -> Loan {
        Loan::try_deserialize(&mut self.svm.get_account(&loan_of(&self.mint, key)).unwrap().data.as_slice()).unwrap()
    }
    fn loan_rent(&self) -> u64 {
        self.svm.minimum_balance_for_rent_exemption(8 + Loan::INIT_SPACE)
    }
    /// ring SOL to key's loan pda by an exit, same as a stake's
    fn fund_loan(&mut self, key: &Pubkey, lamports: u64) {
        let at = loan_of(&self.mint, key);
        self.relay_ok(self.exit_ix(at, lamports, 0));
        if !self.stakes.contains(&at) {
            self.stakes.push(at);
        }
    }
    fn borrow_accounts(&self, key: &Pubkey) -> rings_curve::accounts::Borrow {
        rings_curve::accounts::Borrow {
            curve: curve_of(&self.mint),
            mint: self.mint,
            sol_vault: vault_of(&self.mint),
            token_vault: token_vault_of(&self.mint),
            loan: loan_of(&self.mint, key),
            key: *key,
            tree: self.tree,
            pool_sol: self.pool_sol,
            ring_config: RING_CONFIG,
            pool_program: POOL_PROGRAM,
            token_program: SPL_TOKEN,
            system_program: Pubkey::default(),
            config: config(),
            relayer: self.relayer.pubkey(),
        }
    }
    /// `p` goes in as is, sign it yourself
    fn borrow_as_is(&self, p: Payment, key: &Pubkey, min_sol_out: u64, to: RingRecipient) -> Instruction {
        let mut metas = self.borrow_accounts(key).to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::Borrow { min_sol_out, to, relay_fee: self.stake_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// borrow on `tokens` out of the ring for recipient(6)
    fn borrow_ix(&self, tokens: u64, key: &Pubkey, min_sol_out: u64) -> Instruction {
        let p = self.token_payment(tokens).signing(borrow_terms(&self.mint, &self.tree, self.stake_fee, &recipient(6), key));
        self.borrow_as_is(p, key, min_sol_out, recipient(6))
    }
    /// a stake or borrow its key signs, sent by the relayer
    fn keyed(&mut self, ix: Instruction, key: &Keypair) -> Result<TransactionMetadata, String> {
        let r = self.relayer.insecure_clone();
        self.send(&[ix], &[&r, key])
    }
    fn keyed_fails(&mut self, ix: Instruction, key: &Keypair, needle: &str) {
        refused(self.keyed(ix, key), needle)
    }
    /// locks `tokens` under key's loan, opened on ring SOL (rent + fee), and lends recipient(6) 98% of their share of
    /// pot + lent, all of it out of the pot. Relayer gets the fee and puts up nothing. Returns the loan
    fn borrow_ok(&mut self, tokens: u64, key: &Keypair) -> u64 {
        let k = key.pubkey();
        self.fund_loan(&k, self.loan_rent() + self.stake_fee);
        let at = loan_of(&self.mint, &k);
        let (c, supply, ring, opened) = (self.curve(), self.mint_account().supply, self.ring_tokens(), self.lamports(&at));
        let was = c.tail.rewards;
        let sol = math::loan(was.held, was.paid, supply, tokens).unwrap();
        let r = self.relayer.pubkey();
        let relayer_before = self.lamports(&r);
        let m = self.keyed(self.borrow_ix(tokens, &k, sol), key).unwrap_or_else(|e| panic!("transaction failed: {e}"));
        assert_eq!(deposits(&m), vec![(sol, owner(6))]);
        let (after, l) = (self.curve(), self.loan_account(&k));
        let now = after.tail.rewards;
        assert_eq!((l.mint, l.key, l.tokens, l.owed, l.created_at), (self.mint, k, tokens, sol, self.now()));
        assert_eq!((now.held, now.paid, now.staked, now.stakes, now.claims), (was.held - sol, was.paid + sol, was.staked + tokens, was.stakes + 1, was.claims + 1));
        assert_eq!((after.reserves(), after.fees_owed, after.trades), (c.reserves(), c.fees_owed, c.trades));
        assert_eq!((self.mint_account().supply, self.ring_tokens()), (supply, ring - tokens));
        assert_eq!((self.lamports(&at), self.lamports(&r)), (opened - self.stake_fee, relayer_before + self.stake_fee - 2 * SIG_FEE));
        let ev = Borrowed { mint: self.mint, key: k, tokens, amount: sol, fee: self.stake_fee, pot: now.held, lent: now.paid, locked: now.staked, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        self.out += self.stake_fee;
        self.check_books();
        sol
    }
    fn repay_accounts(&self, key: &Pubkey) -> rings_curve::accounts::Repay {
        rings_curve::accounts::Repay {
            curve: curve_of(&self.mint),
            mint: self.mint,
            sol_vault: vault_of(&self.mint),
            token_vault: token_vault_of(&self.mint),
            loan: loan_of(&self.mint, key),
            key: *key,
            tree: self.tree,
            pool_sol: self.pool_sol,
            pool_tokens: ring_tokens(&self.mint),
            ring_config: RING_CONFIG,
            pool_program: POOL_PROGRAM,
            token_program: SPL_TOKEN,
            system_program: Pubkey::default(),
            config: config(),
            relayer: self.relayer.pubkey(),
        }
    }
    fn repay_as_is(&self, p: Payment, key: &Pubkey, relay_fee: u64) -> Instruction {
        let mut metas = self.repay_accounts(key).to_account_metas(None);
        metas.extend(p.accounts);
        let data = rings_curve::instruction::Repay { tokens_to: recipient(42), sol_to: recipient(43), spl_bump: 255, relay_fee, payment: p.data }.data();
        Instruction::new_with_bytes(rings_curve::ID, &data, metas)
    }
    /// `lamports` of ring SOL into the coin's vault for key's loan
    fn repay_ix(&self, lamports: u64, key: &Pubkey, relay_fee: u64) -> Instruction {
        self.repay_as_is(self.sol_payment(lamports).signing(repay_terms(&self.mint, key)), key, relay_fee)
    }
    /// pays key's loan back, the key signs: tokens into the ring for recipient(42), the loan's SOL less `relay_fee`
    /// for recipient(43). Returns what came back into the pot
    fn repay_ok(&mut self, key: &Keypair, relay_fee: u64) -> u64 {
        let k = key.pubkey();
        let (l, c, ring) = (self.loan_account(&k), self.curve(), self.ring_tokens());
        let at = loan_of(&self.mint, &k);
        let opened = self.lamports(&at);
        let r = self.relayer.insecure_clone();
        let relayer_before = self.lamports(&r.pubkey());
        let m = self.ok(&[self.repay_ix(l.owed, &k, relay_fee)], &[&r, key]);
        assert_eq!(deposits(&m), vec![(l.tokens, owner(42)), (opened - relay_fee, owner(43))]);
        assert!(self.svm.get_account(&at).is_none_or(|a| a.lamports == 0 && a.data.is_empty()));
        let (after, was) = (self.curve(), c.tail.rewards);
        let now = after.tail.rewards;
        assert_eq!((now.held, now.paid, now.staked, now.stakes, now.claims), (was.held + l.owed, was.paid - l.owed, was.staked - l.tokens, was.stakes - 1, was.claims));
        assert_eq!((after.reserves(), after.fees_owed, self.ring_tokens()), (c.reserves(), c.fees_owed, ring + l.tokens));
        assert_eq!(self.lamports(&r.pubkey()), relayer_before + relay_fee - 2 * SIG_FEE);
        let ev = Repaid { mint: self.mint, key: k, tokens: l.tokens, amount: l.owed, fee: relay_fee, back: opened - relay_fee, pot: now.held, lent: now.paid, locked: now.staked, time: self.now() };
        assert_eq!(events(&m), vec![ev.data()]);
        self.out += relay_fee;
        self.check_books();
        l.owed
    }
}

#[test]
fn create_mints_the_whole_supply_into_the_curve_and_ends_minting() {
    let e = Env::new();
    let mint = e.mint_account();
    assert_eq!(mint.supply, math::TOTAL_SUPPLY);
    assert_eq!(mint.decimals, 6);
    assert!(mint.mint_authority.is_none());
    assert!(mint.freeze_authority.is_none());
    let c = e.curve();
    assert_eq!(c.mint, e.mint);
    assert_eq!((c.sol_reserve, c.tokens_for_sale, c.fees_owed, c.bonded), (0, math::CURVE_TOKENS, 0, false));
    assert_eq!(c.fee_bps, FEE);
    assert_eq!(c.reserves().market_cap(math::TOTAL_SUPPLY), 30 * SOL);
    assert_eq!(c.tail, rings_curve::Tail::default());
    assert_eq!(e.svm.get_account(&curve_of(&e.mint)).unwrap().data.len(), 244);
    e.check_books();
}

#[test]
fn an_opening_fee_falls_to_the_coins_own_on_buys_and_sales_alike() {
    let mut e = Env::opened(5_000, 600);
    assert_eq!(e.curve().tail.opening, Opening { fee_bps: 5_000, seconds: 600 });
    // a clock slightly behind created_at counts as second 0
    for (age, fee) in [(-2, 5_000), (0, 5_000), (60, 3_686), (120, 2_634), (300, 757), (599, 151), (600, 150), (100_000, 150)] {
        e.after_creation(age);
        let got = e.buy_paying(SOL, fee);
        e.sell_paying(got / 2, fee);
    }
}

#[test]
fn a_sale_quoted_at_the_coins_own_fee_is_refused_while_its_coin_opens() {
    let mut e = Env::opened(5_000, 600);
    let got = e.buy_paying(SOL, 5_000);
    e.after_creation(300);
    let c = e.curve();
    let at = |fee_bps| math::sell(&math::Reserves { fee_bps, ..c.reserves() }, got).unwrap().sol_out;
    e.relay_fails(e.sell_ix(got, at(REWARDS_FEE), recipient(3)), "Slippage");
    e.relay_fails(e.sell_ix(got, at(757) + 1, recipient(3)), "Slippage");
    let after = e.curve();
    assert_eq!((after.reserves(), after.fees_owed, after.trades), (c.reserves(), c.fees_owed, c.trades));
    e.sell_paying(got, 757);
}

#[test]
fn an_opening_ends_when_its_coin_bonds() {
    let mut e = Env::opened(9_000, 3_600);
    // the bonding buy pays the opening fee too: at 85.65% it costs ~7x the SOL the curve needs, the rest comes back
    e.after_creation(60);
    assert_eq!(e.buy_paying(2_000 * SOL, 8_565), math::CURVE_TOKENS);
    assert!(e.curve().bonded);
    // once bonded the pool charges the coin's own fee right away, the opening would still be at 66.02% at 360s
    let got = e.buy_paying(SOL, REWARDS_FEE);
    e.sell_at_own_fee(got / 2);
    let who = e.relayer.insecure_clone();
    e.boost_ok(&who, 300);
    e.after_creation(360);
    e.buy_paying(SOL, REWARDS_FEE);
    e.sell_at_own_fee(got / 2);
}

#[test]
fn openings_outside_their_limits_are_refused() {
    let mut e = Env::new();
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    let ix = |e: &Env, fee_bps, seconds| e.launch_ix(&mint.pubkey(), "Refused", "NO", "", e.creation_payment(&mint.pubkey()), Opening { fee_bps, seconds });
    for (fee_bps, seconds) in [(FEE, 60), (0, 60), (9_901, 60), (u16::MAX, 60), (5_000, 0), (5_000, 86_401), (5_000, u32::MAX)] {
        e.fails(&[ix(&e, fee_bps, seconds)], &[&r, &mint], "BadOpening");
    }
    // truncated it's neither an opening nor none
    let mut cut = ix(&e, 5_000, 60);
    cut.data.pop();
    e.fails(&[cut], &[&r, &mint], "InstructionDidNotDeserialize");
    // in its limits but w/o rewards or a floor the extra would have nowhere to go, w/ a first buy too
    for (fee_bps, seconds) in [(FEE + 1, 1), (9_900, 86_400)] {
        e.fails(&[ix(&e, fee_bps, seconds)], &[&r, &mint], "OpeningNeedsPayee");
    }
    let opening = Opening { fee_bps: 5_000, seconds: 60 };
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), e.first_buy_payment(m, SOL, &recipient(1)), opening), "OpeningNeedsPayee");
    for (fee_bps, seconds) in [(REWARDS_FEE + 1, 1), (9_900, 86_400)] {
        e.mint = e.create_launch("Allowed", "YES", "", Launch { opening: Opening { fee_bps, seconds }, ..floor() }).0;
        e.buy_paying(SOL, fee_bps);
    }
}

#[test]
fn an_opening_is_logged_beside_the_creation() {
    let mut e = Env::new();
    let opening = Opening { fee_bps: 2_500, seconds: 300 };
    let (mint, m) = e.create_launch("Opening", "OPEN", "", Launch { opening, ..holders() });
    let logged = events(&m);
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[1], OpeningSet { mint, fee_bps: 2_500, seconds: 300 }.data());
    assert_eq!((logged[1].len(), &logged[1][40..]), (46, &[0xc4, 0x09, 0x2c, 0x01, 0, 0][..]));
    assert_eq!(events(&e.create_launch("Plain", "PLAIN", "", Opening::default()).1).len(), 1);
}

#[test]
fn calls_and_coins_from_before_openings_and_rewards_work_as_they_did() {
    let mut e = Env::new();
    // w/o opening or rewards the ix data ends at the payment, same as a legacy client's call
    let p = e.creation_payment(&e.mint);
    let ix = e.create_ix(&e.mint, "Same", "SAME", "", p.clone());
    assert!(ix.data.ends_with(&p.data));
    // fakes a legacy coin: curve acct cut to `len`, fee set to 1%
    let old = |e: &mut Env, len: usize| {
        let mut acc = e.svm.get_account(&curve_of(&e.mint)).unwrap();
        acc.data.truncate(len);
        acc.data[89..91].copy_from_slice(&OLD_FEE.to_le_bytes());
        e.svm.set_account(curve_of(&e.mint), acc).unwrap();
    };
    // 125 bytes ends before the opening: trades at 1% on the curve and in the pool, size untouched
    old(&mut e, 125);
    assert_eq!(e.curve().tail, rings_curve::Tail::default());
    let got = e.buy_paying(SOL, OLD_FEE);
    e.sell_at_own_fee(got / 3);
    e.buy_paying(150 * SOL, OLD_FEE);
    assert!(e.curve().bonded);
    let who = e.relayer.insecure_clone();
    e.boost_ok(&who, 300);
    let got = e.buy_paying(SOL, OLD_FEE);
    e.sell_at_own_fee(got);
    assert_eq!(e.svm.get_account(&curve_of(&e.mint)).unwrap().data.len(), 125);
    // 131 bytes ends right after the opening, so it falls from that to 1%, the whole fee to the platform. made w/ a
    // payee because new openings need one, the cut drops it
    let opening = Opening { fee_bps: 5_000, seconds: 600 };
    e.mint = e.create_launch("Old", "OLD", "", Launch { opening, ..holders() }).0;
    old(&mut e, 131);
    assert_eq!(e.curve().tail, rings_curve::Tail { opening, ..Default::default() });
    e.after_creation(60);
    let got = e.buy_paying(SOL, 3_673);
    e.after_creation(600);
    e.sell_paying(got / 2, OLD_FEE);
    let c = e.curve();
    assert_eq!((c.tail.opening, c.tail.rewards, c.fee_bps), (opening, Default::default(), OLD_FEE));
    assert_eq!(e.svm.get_account(&curve_of(&e.mint)).unwrap().data.len(), 131);
}

#[test]
fn a_creation_is_paid_from_the_ring_and_names_no_wallet() {
    let e = Env::new();
    // ring paid the vault rent + the relayer's costs (Env::create already checks the relayer is paid back exactly)
    assert_eq!(e.ring_sol(), RING_SOL - e.creation_cost() - e.vault_rent());
    assert_eq!(e.lamports(&vault_of(&e.mint)), e.vault_rent());
    // coin accts only point at the curve, nothing names who paid
    assert_eq!(e.svm.get_account(&e.mint).unwrap().owner, SPL_TOKEN);
    assert_eq!(e.tokens(&token_vault_of(&e.mint)), math::TOTAL_SUPPLY);
}

#[test]
fn a_creation_needs_a_ring_transfer_covering_the_vaults_rent() {
    let mut e = Env::new();
    let (rent, cost) = (e.vault_rent(), e.creation_cost());
    let mint = Keypair::new();
    let vault = vault_of(&mint.pubkey());
    // nothing, less than the vault rent, or paid somewhere else
    for p in [e.sol_payment_to(0, vault), e.sol_payment_to(rent - 1, vault), e.sol_payment_to(cost + rent, Pubkey::new_unique())] {
        let r = e.relayer.insecure_clone();
        e.fails(&[e.create_ix(&mint.pubkey(), "N", "N", "", p)], &[&r, &mint], "BadPayment");
    }
    // Only a ring transfer will do
    for data in [vec![], vec![RING_DEPOSIT], vec![16], vec![20], vec![21], vec![24]] {
        e.create_fails(Payment { data, ..e.sol_payment_to(cost + rent, vault) }, "BadPayment");
    }
    // the vault rent alone is enough, the relayer just eats its own costs.
    let r = e.relayer.insecure_clone();
    let before = e.lamports(&r.pubkey());
    e.ok(&[e.create_ix(&mint.pubkey(), "N", "N", "", e.sol_payment_to(rent, vault))], &[&r, &mint]);
    assert_eq!(e.lamports(&vault), rent);
    assert!(e.lamports(&r.pubkey()) < before);
}

#[test]
fn bad_names_are_refused() {
    let mut e = Env::new();
    for (name, symbol, uri, err) in [("", "X", "", "BadName"), (&"n".repeat(33)[..], "X", "", "BadName"), ("N", "", "", "BadSymbol"), ("N", "ELEVENCHARS", "", "BadSymbol"), ("N", "X", &"u".repeat(201)[..], "BadUri")] {
        let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
        let ix = e.create_ix(&mint.pubkey(), name, symbol, uri, e.creation_payment(&mint.pubkey()));
        e.fails(&[ix], &[&r, &mint], err);
    }
}

#[test]
fn only_the_configs_relayer_creates_and_trades_and_any_relayer_sends_exits() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let held = e.ring_tokens();
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), 10 * SOL).unwrap();
    let relayer = std::mem::replace(&mut e.relayer, stranger);
    e.relay_fails(e.buy_ix(SOL, 0, recipient(2), None), "NotRelayer");
    e.relay_fails(e.sell_ix(held, 0, recipient(2)), "NotRelayer");
    let mint = Keypair::new();
    e.create_fails(e.creation_payment(&mint.pubkey()), "NotRelayer");
    // An exit's proof already names the wallet so anyone can send it
    let to = Pubkey::new_unique();
    e.relay_ok(e.exit_ix(to, SOL, 10_000));
    assert_eq!(e.lamports(&to), SOL - 10_000);
    e.out += SOL;
    e.relayer = relayer;
    assert_eq!(e.curve().trades, 1);
    e.check_books();
}

#[test]
fn the_upgrade_authority_names_the_relayer() {
    let mut e = Env::new();
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.fails(&[e.set_relayer_ix(&stranger.pubkey(), &stranger.pubkey(), stranger.pubkey())], &[&stranger], "NotUpgradeAuthority");
    let a = e.authority.insecure_clone();
    let next = Keypair::new();
    e.svm.airdrop(&next.pubkey(), 10 * SOL).unwrap();
    e.ok(&[e.set_relayer_ix(&a.pubkey(), &a.pubkey(), next.pubkey())], &[&a]);
    let c = Config::try_deserialize(&mut e.svm.get_account(&config()).unwrap().data.as_slice()).unwrap();
    assert_eq!(c.relayer, next.pubkey());
    e.relay_fails(e.buy_ix(SOL, 0, recipient(1), None), "NotRelayer");
    e.relayer = next;
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    e.check_books();
}

#[test]
fn a_listed_relayer_creates_and_trades_like_ours_until_its_taken_off() {
    let mut e = Env::new();
    let ours = e.relay_as_listed();
    let got = e.buy_paying(SOL, FEE);
    e.sell_paying(got / 2, FEE);
    e.create("Second Ring", "RING2", "https://rings.run/c/2.json");
    // off the list its anyone again, ours never stopped
    e.list_relayers(&[]);
    e.relay_fails(e.buy_ix(SOL, 0, recipient(2), None), "NotRelayer");
    e.relay_fails(e.sell_ix(got / 4, 0, recipient(2)), "NotRelayer");
    let mint = Keypair::new();
    e.create_fails(e.creation_payment(&mint.pubkey()), "NotRelayer");
    e.relayer = ours;
    e.sell_paying(got / 4, FEE);
    assert_eq!(e.curve().trades, 3);
    e.check_books();
}

#[test]
fn a_listed_relayer_stakes_hands_in_and_lends_but_payouts_and_refills_stay_with_ours() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(20 * SOL, REWARDS_FEE);
    let ours = e.relay_as_listed();
    let other = e.relayer.insecure_clone();
    let (key, recs) = (Keypair::new(), records(50, 2));
    let k = key.pubkey();
    e.stake_ok(got / 2, &key, &recs);
    e.clock(START + 2 * HOUR);
    let heads = chain(&recs);
    e.relay_fails(e.payout_ix(&k, recs[0].clone(), heads[1], 0), "NotRelayer");
    e.fails(&[e.refill_ix(&k, chain(&records(60, 2))[0], 0)], &[&other, &key], "NotRelayer");
    e.relayer = ours;
    let owed = e.owed_now(&k);
    assert_eq!(e.payout_ok(&k, &recs, 0, 0), owed);
    // a hand in goes like a trade, so do loans
    e.relayer = other;
    e.mint = e.create_launch("Floor", "FLR", "", floor()).0;
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    e.hand_in_ok(got / 4);
    e.mint = e.create_launch("Loans", "LEND", "", loans()).0;
    let (got, key) = (e.buy_paying(40 * SOL, REWARDS_FEE), Keypair::new());
    e.borrow_ok(got / 4, &key);
    e.repay_ok(&key, 0);
    e.check_books();
}

#[test]
fn only_the_upgrade_authority_lists_relayers_and_16_at_most() {
    let mut e = Env::new();
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.fails(&[e.set_relayers_ix(&stranger.pubkey(), &stranger.pubkey(), vec![stranger.pubkey()])], &[&stranger], "NotUpgradeAuthority");
    let keys: Vec<Pubkey> = (0..=MAX_RELAYERS).map(|_| Pubkey::new_unique()).collect();
    let a = e.authority.insecure_clone();
    e.fails(&[e.set_relayers_ix(&a.pubkey(), &a.pubkey(), keys.clone())], &[&a], "TooManyRelayers");
    let m = e.list_relayers(&keys[..MAX_RELAYERS]);
    assert_eq!(events(&m), vec![RelayersSet { relayers: keys[..MAX_RELAYERS].to_vec() }.data()]);
    let c = e.config_account();
    assert_eq!((c.relayer, c.others.0), (e.relayer.pubkey(), keys[..MAX_RELAYERS].to_vec()));
    // a shorter list leaves nothing of the long one behind
    e.list_relayers(&keys[3..5]);
    assert_eq!(e.config_account().others.0, keys[3..5].to_vec());
    assert_eq!(e.svm.get_account(&config()).unwrap().data.len(), 8 + Config::INIT_SPACE);
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    e.check_books();
}

#[test]
fn a_config_from_before_the_list_still_trades_and_grows_on_its_first_list() {
    let mut e = Env::new();
    // what the deployed programs hold: relayer and bump, rent for just those
    let mut acc = e.svm.get_account(&config()).unwrap();
    acc.data.truncate(8 + 33);
    acc.lamports = e.svm.minimum_balance_for_rent_exemption(8 + 33);
    e.svm.set_account(config(), acc).unwrap();
    assert!(e.config_account().others.0.is_empty());
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let (a, ours) = (e.authority.insecure_clone(), e.relayer.pubkey());
    e.fails(&[e.set_relayer_ix(&a.pubkey(), &a.pubkey(), ours)], &[&a], "ConstraintSpace");
    e.list_relayers(&[]);
    let acc = e.svm.get_account(&config()).unwrap();
    let full = 8 + Config::INIT_SPACE;
    assert_eq!((acc.data.len(), acc.lamports), (full, e.svm.minimum_balance_for_rent_exemption(full)));
    e.ok(&[e.set_relayer_ix(&a.pubkey(), &a.pubkey(), ours)], &[&a]);
    e.relay_ok(e.buy_ix(SOL, 0, recipient(2), None));
    e.check_books();
}

#[test]
fn tokens_never_leave_the_ring() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let (mint, held) = (e.mint, e.ring_tokens());
    let wallet = Pubkey::new_unique();
    let theirs = e.token_account(&wallet, &mint, 0);
    // out through an exit, alone or next to its SOL
    let to = Pubkey::new_unique();
    let p = e.transfer(&[Leg::Tokens(held, mint, theirs)], &notes());
    e.relay_fails(e.exit_with(to, p, 0), "TokensStayInRing");
    let p = e.transfer(&[Leg::Sol(SOL, exit_vault_of(&to)), Leg::Tokens(held, mint, theirs)], &notes());
    e.relay_fails(e.exit_with(to, p, 0), "TokensStayInRing");
    // next to a buy's SOL, a sell's tokens or a create's payment
    let p = e.transfer(&[Leg::Sol(SOL, vault_of(&mint)), Leg::Tokens(1, mint, theirs)], &notes());
    e.relay_fails(e.buy_with(p, 0, recipient(2), None), "TokensStayInRing");
    let p = e.transfer(&[Leg::Tokens(held / 2, mint, token_vault_of(&mint)), Leg::Tokens(1, mint, theirs)], &notes());
    e.relay_fails(e.sell_with(p, 0, recipient(2)), "TokensStayInRing");
    let coin = Keypair::new();
    let p = e.transfer(&[Leg::Sol(e.creation_cost() + e.vault_rent(), vault_of(&coin.pubkey())), Leg::Tokens(1, mint, theirs)], &notes());
    e.create_fails(p, "TokensStayInRing");
    // even into the curve's own token acct, unless it's a sell
    e.relay_fails(e.buy_with(e.token_payment(held), 0, recipient(2), None), "TokensStayInRing");
    let p = e.transfer(&[Leg::Tokens(held, mint, token_vault_of(&mint))], &notes());
    let exit = e.exit_with(to, p, 0);
    e.relay_fails(exit, "TokensStayInRing");
    assert_eq!((e.tokens(&theirs), e.ring_tokens()), (0, held));
    e.check_books();
}

#[test]
fn tokens_never_come_in_from_a_wallet() {
    let mut e = Env::new();
    let member = Keypair::new();
    e.svm.airdrop(&member.pubkey(), 10 * SOL).unwrap();
    let mint = e.mint;
    let theirs = e.token_account(&member.pubkey(), &mint, 1_000);
    // a tokens-in leg next to a buy's SOL
    let p = e.transfer(&[Leg::Sol(SOL, vault_of(&mint)), Leg::TokensIn(1_000, mint, member.pubkey(), theirs)], &notes());
    let r = e.relayer.insecure_clone();
    e.fails(&[e.buy_with(p, 0, recipient(1), None)], &[&r, &member], "TokensStayInRing");
    // or an exit's
    let to = Pubkey::new_unique();
    let p = e.transfer(&[Leg::Sol(SOL, exit_vault_of(&to)), Leg::TokensIn(1_000, mint, member.pubkey(), theirs)], &notes());
    e.fails(&[e.exit_with(to, p, 0)], &[&r, &member], "TokensStayInRing");
    assert_eq!(e.tokens(&theirs), 1_000);
    e.check_books();
}

#[test]
fn ring_transfers_make_no_note_outside_the_ring() {
    let mut e = Env::new();
    let mint = e.mint;
    let p = e.transfer(&[Leg::Sol(SOL, vault_of(&mint))], &leaving());
    e.relay_fails(e.buy_with(p, 0, recipient(1), None), "NoteOutsideRing");
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let held = e.ring_tokens();
    let p = e.transfer(&[Leg::Tokens(held, mint, token_vault_of(&mint))], &leaving());
    e.relay_fails(e.sell_with(p, 0, recipient(2)), "NoteOutsideRing");
    let to = Pubkey::new_unique();
    let p = e.transfer(&[Leg::Sol(SOL, exit_vault_of(&to))], &leaving());
    e.relay_fails(e.exit_with(to, p, 0), "NoteOutsideRing");
    let coin = Keypair::new();
    let p = e.transfer(&[Leg::Sol(e.creation_cost() + e.vault_rent(), vault_of(&coin.pubkey()))], &leaving());
    e.create_fails(p, "NoteOutsideRing");
    // shortest one there is: tag, len 1, scheme 3, no ciphertext
    let p = e.transfer(&[Leg::Sol(SOL, vault_of(&mint))], &[Out(false, Some(vec![1, 1, 0, 0, 0, 3]))]);
    e.relay_fails(e.buy_with(p, 0, recipient(1), None), "NoteOutsideRing");
    // data that only looks like one (a dummy's random bytes can): wrong len, not encrypted, other scheme
    let mut long = encrypted(3);
    long[1] = 10;
    let mut plain = encrypted(3);
    plain[0] = 0;
    let outs = [Out(false, Some(long)), Out(true, Some(plain)), Out(false, Some(encrypted(4))), Out(false, Some(vec![])), Out(true, Some(vec![1, 0, 0, 0, 0]))];
    let p = e.transfer(&[Leg::Sol(SOL, vault_of(&mint))], &outs);
    e.relay_ok(e.buy_with(p, 0, recipient(3), None));
    assert_eq!(e.curve().trades, 2);
    e.check_books();
}

#[test]
fn ring_transfers_the_pool_would_read_otherwise_are_refused() {
    let mut e = Env::new();
    // offsets w/ one SOL leg and notes(): leg count 58, leg kind 59, the two options 68/69, output count 70,
    // first output's owner tag 103, its data option 136 and its len 137
    let at = |i: usize, b: u8| {
        move |d: &mut Vec<u8>| d[i] = b
    };
    let cut = |n: usize| move |d: &mut Vec<u8>| d.truncate(n);
    let edits: Vec<Box<dyn Fn(&mut Vec<u8>)>> = vec![
        Box::new(cut(58)),
        Box::new(cut(64)),
        Box::new(cut(150)),
        Box::new(at(59, 4)),
        Box::new(at(68, 2)),
        Box::new(at(69, 2)),
        Box::new(at(103, 2)),
        Box::new(at(136, 2)),
        Box::new(at(138, 0xff)),
    ];
    let p = e.sol_payment(SOL);
    assert_eq!((p.data[58], p.data[59], p.data[70], p.data[103], p.data[136], p.data[137]), (1, 1, 3, 0, 1, 14));
    for edit in edits {
        let mut p = e.sol_payment(SOL);
        edit(&mut p.data);
        e.relay_fails(e.buy_with(p, 0, recipient(1), None), "BadRingCall");
    }
    assert_eq!(e.curve().trades, 0);
    e.check_books();
}

#[test]
fn buy_then_sell_back() {
    let mut e = Env::new();
    let q = math::buy(&e.curve().reserves(), SOL).unwrap();
    let ring = e.ring_sol();
    let m = e.relay_ok(e.buy_ix(SOL, q.tokens_out, recipient(1), None));
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    assert_eq!(e.ring_tokens(), q.tokens_out);
    assert_eq!(e.ring_sol(), ring - SOL);
    let c = e.curve();
    assert_eq!((c.sol_reserve, c.fees_owed, c.trades), (q.net, q.fee, 1));
    e.check_books();

    let s = math::sell(&c.reserves(), q.tokens_out).unwrap();
    let m = e.relay_ok(e.sell_ix(q.tokens_out, s.sol_out, recipient(2)));
    assert_eq!(deposits(&m), vec![(s.sol_out, owner(2))]);
    assert_eq!(e.ring_tokens(), 0);
    assert_eq!(e.ring_sol(), ring - SOL + s.sol_out);
    // ~1.6% lost to the two fees, nothing gained
    assert!(s.sol_out < SOL && s.sol_out > 97 * SOL / 100, "{}", s.sol_out);
    let c = e.curve();
    assert_eq!(c.tokens_for_sale, math::CURVE_TOKENS);
    assert_eq!(c.fees_owed, q.fee + s.fee);
    e.check_books();
}

#[test]
fn a_trade_pays_out_only_as_its_payment_signs() {
    let mut e = Env::new();
    let (mint, tree, fee) = (e.mint, e.tree, 10_000);
    let other = e.create("Other", "OTHER", "");
    e.relay_fee = fee;
    let (to, refund) = (recipient(1), recipient(2));
    let pay = e.sol_payment(SOL).signing(terms(BUY_TERMS, &mint, &tree, fee, &to, Some(&refund)));
    // where the tokens go, field by field
    for t in altered(&to) {
        e.relay_fails(e.buy_as_is(pay.clone(), 0, t, Some(refund.clone())), "TermsNotSigned");
    }
    // where unspent SOL goes
    for r in altered(&refund).into_iter().map(Some).chain([Some(to.clone()), None]) {
        e.relay_fails(e.buy_as_is(pay.clone(), 0, to.clone(), r), "TermsNotSigned");
    }
    let unrefunded = e.sol_payment(SOL).signing(terms(BUY_TERMS, &mint, &tree, fee, &to, None));
    e.relay_fails(e.buy_as_is(unrefunded, 0, to.clone(), Some(refund.clone())), "TermsNotSigned");
    // the relay fee
    for f in [0, fee - 1, fee + 1, MAX_RELAY_FEE] {
        e.relay_fee = f;
        e.relay_fails(e.buy_as_is(pay.clone(), 0, to.clone(), Some(refund.clone())), "TermsNotSigned");
    }
    e.relay_fee = fee;
    // the tree it lands in
    let mut ix = e.buy_as_is(pay.clone(), 0, to.clone(), Some(refund.clone()));
    ix.accounts[4].pubkey = Pubkey::new_unique();
    e.relay_fails(ix, "TermsNotSigned");
    // signed for a sell or another coin, or not signed at all (like a create's or an exit's payment)
    for hash in [terms(SELL_TERMS, &mint, &tree, fee, &to, Some(&refund)), terms(BUY_TERMS, &other, &tree, fee, &to, Some(&refund)), [0; 32]] {
        e.relay_fails(e.buy_as_is(e.sol_payment(SOL).signing(hash), 0, to.clone(), Some(refund.clone())), "TermsNotSigned");
    }
    e.relay_fails(e.buy_as_is(e.sol_payment(SOL), 0, to.clone(), Some(refund.clone())), "TermsNotSigned");
    assert_eq!(e.curve().trades, 0);
    // as signed it goes through. min out isn't part of the terms so it can be set after signing.
    let q = math::buy(&e.curve().reserves(), SOL - fee).unwrap();
    e.relay_fails(e.buy_as_is(pay.clone(), q.tokens_out + 1, to.clone(), Some(refund.clone())), "Slippage");
    let m = e.trade_ok(e.buy_as_is(pay, q.tokens_out, to, Some(refund)));
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);

    // same for a sell
    let to = recipient(3);
    let pay = e.token_payment(q.tokens_out).signing(terms(SELL_TERMS, &mint, &tree, fee, &to, None));
    for t in altered(&to) {
        e.relay_fails(e.sell_as_is(pay.clone(), 0, t), "TermsNotSigned");
    }
    for f in [0, fee - 1, fee + 1, MAX_RELAY_FEE] {
        e.relay_fee = f;
        e.relay_fails(e.sell_as_is(pay.clone(), 0, to.clone()), "TermsNotSigned");
    }
    e.relay_fee = fee;
    let mut ix = e.sell_as_is(pay.clone(), 0, to.clone());
    ix.accounts[4].pubkey = Pubkey::new_unique();
    e.relay_fails(ix, "TermsNotSigned");
    for hash in [terms(BUY_TERMS, &mint, &tree, fee, &to, None), terms(SELL_TERMS, &other, &tree, fee, &to, None), [0; 32]] {
        e.relay_fails(e.sell_as_is(e.token_payment(q.tokens_out).signing(hash), 0, to.clone()), "TermsNotSigned");
    }
    e.relay_fails(e.sell_as_is(e.token_payment(q.tokens_out), 0, to.clone()), "TermsNotSigned");
    assert_eq!((e.curve().trades, e.ring_tokens()), (1, q.tokens_out));
    let s = math::sell(&e.curve().reserves(), q.tokens_out).unwrap();
    e.relay_fails(e.sell_as_is(pay.clone(), s.sol_out - fee + 1, to.clone()), "Slippage");
    let m = e.trade_ok(e.sell_as_is(pay, s.sol_out - fee, to));
    assert_eq!(deposits(&m), vec![(s.sol_out - fee, owner(3))]);
    e.check_books();
}

#[test]
fn slippage_and_dust_move_nothing() {
    let mut e = Env::new();
    let q = math::buy(&e.curve().reserves(), SOL).unwrap();
    e.relay_fails(e.buy_ix(SOL, q.tokens_out + 1, recipient(1), None), "Slippage");
    e.relay_fails(e.buy_ix(1, 0, recipient(1), None), "TooSmall");
    e.relay_ok(e.buy_ix(SOL, q.tokens_out, recipient(1), None));
    let s = math::sell(&e.curve().reserves(), q.tokens_out).unwrap();
    e.relay_fails(e.sell_ix(q.tokens_out, s.sol_out + 1, recipient(2)), "Slippage");
    e.relay_fails(e.sell_ix(1, 0, recipient(2)), "TooSmall");
    // more than the ring holds, the pool itself refuses
    refused(e.relay(e.sell_ix(q.tokens_out + 1, 0, recipient(2))), "insufficient funds");
    assert_eq!(e.curve().trades, 1);
    e.check_books();
}

#[test]
fn the_buy_that_sells_out_bonds_at_420_refunds_the_rest_and_the_pool_trades_on() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(20 * SOL, 0, recipient(1), None));
    let mut held = vec![e.ring_tokens()];
    let q = math::buy(&e.curve().reserves(), 150 * SOL).unwrap();
    assert!(q.bonds);
    let before = e.ring_sol();
    let m = e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(2), Some(recipient(3))));
    // buyer gets the rest of the curve, the SOL it didn't need goes back into the ring for the refund recipient
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(2)), (150 * SOL - q.sol_in, owner(3))]);
    assert_eq!(e.ring_sol(), before - q.sol_in);
    held.push(q.tokens_out);
    let c = e.curve();
    assert!(c.bonded && c.bonded_at >= START && c.created_at >= START);
    assert_eq!((c.base_sol, c.tokens_for_sale, c.pool_tokens), (0, 0, math::POOL_TOKENS));
    let mc = c.reserves().market_cap(math::TOTAL_SUPPLY);
    assert!((420 * SOL).abs_diff(mc) < 1_000, "{mc}");
    let end = (math::BASE_SOL as u128 * math::BASE_TOKENS as u128).div_ceil(math::TOKENS_END as u128) as u64 - math::BASE_SOL;
    assert!(c.sol_reserve >= end && c.sol_reserve < end + 10, "{}", c.sol_reserve);
    assert_eq!(e.tokens(&token_vault_of(&e.mint)), math::POOL_TOKENS);
    e.check_books();

    // then the pool: one buy, everyone sells everything back, and the pool still holds SOL at the end
    let q = math::buy(&e.curve().reserves(), SOL).unwrap();
    e.relay_ok(e.buy_ix(SOL, q.tokens_out, recipient(4), None));
    held.push(q.tokens_out);
    assert!(e.curve().reserves().market_cap(math::TOTAL_SUPPLY) > mc);
    e.check_books();
    for (i, h) in held.into_iter().enumerate() {
        let s = math::sell(&e.curve().reserves(), h).unwrap();
        let m = e.relay_ok(e.sell_ix(h, s.sol_out, recipient(10 + i as u8)));
        assert_eq!(deposits(&m), vec![(s.sol_out, owner(10 + i as u8))]);
        e.check_books();
    }
    let c = e.curve();
    assert_eq!(c.pool_tokens, math::TOTAL_SUPPLY);
    assert_eq!(e.ring_tokens(), 0);
    assert!(c.sol_reserve > 18 * SOL, "{}", c.sol_reserve);
}

#[test]
fn a_refund_recipient_is_needed_only_for_sol_the_bonding_buy_did_not_cost() {
    let mut e = Env::new();
    let q = math::buy(&e.curve().reserves(), 150 * SOL).unwrap();
    assert!(q.bonds && q.sol_in < 150 * SOL);
    e.relay_fails(e.buy_ix(150 * SOL, 0, recipient(1), None), "NoRefundRecipient");
    assert_eq!(e.curve().trades, 0);
    // a buy that doesn't bond just ignores the refund recipient
    let small = math::buy(&e.curve().reserves(), SOL).unwrap();
    let m = e.relay_ok(e.buy_ix(SOL, 0, recipient(1), Some(recipient(2))));
    assert_eq!(deposits(&m), vec![(small.tokens_out, owner(1))]);
    // paying exactly what the rest of the curve costs leaves nothing to refund
    let q = math::buy(&e.curve().reserves(), 150 * SOL).unwrap();
    let m = e.relay_ok(e.buy_ix(q.sol_in, 0, recipient(3), None));
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(3))]);
    assert!(e.curve().bonded);
    e.check_books();
}

#[test]
fn the_boost_burns_15_sol_of_the_coin_in_five_minutes_and_leaves_the_rest_to_the_platform() {
    let mut e = Env::new();
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.relay_ok(e.buy_ix(20 * SOL, 0, recipient(1), None));
    e.fails(&[e.boost_ix()], &[&stranger], "NothingToBoost");
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(2), Some(recipient(3))));
    let (mc, fees) = (e.curve().reserves().market_cap(math::TOTAL_SUPPLY), e.curve().fees_owed);
    for secs in [0, 4] {
        e.after_bonding(secs);
        e.fails(&[e.boost_ix()], &[&stranger], "NothingToBoost");
    }
    // Anyone can send it and the clock decides how much. trades keep going in between
    let (mut spent, mut t, mut held) = (0, 0, 0);
    for i in 0..24 {
        t += 6 + (i * 7) % 11;
        let b = e.boost_ok(&stranger, t);
        spent += b.sol;
        assert_eq!((spent, b.rest), (math::BOOST_SOL * t / math::BOOST_SECONDS, 0));
        e.fails(&[e.boost_ix()], &[&stranger], "NothingToBoost");
        if i % 3 == 0 {
            let q = math::buy(&e.curve().reserves(), SOL).unwrap();
            e.relay_ok(e.buy_ix(SOL, q.tokens_out, recipient(4), None));
            held += q.tokens_out;
        } else if i % 5 == 0 {
            let s = math::sell(&e.curve().reserves(), held / 2).unwrap();
            e.relay_ok(e.sell_ix(held / 2, s.sol_out, recipient(5)));
            held -= held / 2;
        }
        e.check_books();
    }
    assert!(t < math::BOOST_SECONDS && e.curve().reserves().market_cap(math::TOTAL_SUPPLY) > 13 * (mc / 10));
    let trade_fees = e.curve().fees_owed - fees;
    let last = e.boost_ok(&stranger, math::BOOST_SECONDS + 2);
    assert_eq!(spent + last.sol, math::BOOST_SOL);
    assert!(last.rest > 368 * SOL / 100 && last.rest < 5 * SOL, "{}", last.rest);
    for secs in [math::BOOST_SECONDS + 2, 100_000] {
        e.after_bonding(secs);
        e.fails(&[e.boost_ix()], &[&stranger], "NothingToBoost");
    }
    // the rest is the platform's, claimed along with the fees
    let (a, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
    e.svm.airdrop(&to, 1_000_000_000).unwrap();
    let owed = fees + trade_fees + last.rest;
    e.ok(&[e.claim_ix(&a.pubkey(), &to)], &[&a]);
    assert_eq!(e.lamports(&to), 1_000_000_000 + owed);
    e.out += owed;
    e.check_books();
    // and what's left still pays every holder, the reserve ends up under 1000 lamports
    while e.ring_tokens() > 0 {
        let part = e.ring_tokens().min(90_000_000_000_000);
        e.relay_ok(e.sell_ix(part, 0, recipient(6)));
        e.check_books();
    }
    assert!(e.curve().sol_reserve < 1_000, "{}", e.curve().sol_reserve);
}

#[test]
fn a_boost_sent_late_catches_up_at_once() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(1), Some(recipient(2))));
    let r = e.relayer.insecure_clone();
    let b = e.boost_ok(&r, 86_400);
    assert_eq!(b.sol, math::BOOST_SOL);
    assert!(b.burned > 30_530_000_000_000 && b.burned < 30_550_000_000_000, "{}", b.burned);
    assert!(b.rest > 426 * SOL / 100 && b.rest < 428 * SOL / 100, "{}", b.rest);
    let held = e.ring_tokens();
    let s = math::sell(&e.curve().reserves(), held).unwrap();
    e.relay_ok(e.sell_ix(held, s.sol_out, recipient(3)));
    e.check_books();
    assert!(e.curve().sol_reserve < 10);
}

#[cfg(feature = "devnet")]
#[test]
fn a_coin_an_earlier_program_bonded_trades_on_and_gets_its_boost() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(1), Some(recipient(2))));
    let r = e.curve().reserves();
    // an old coin still has base_sol (the curve's virtual SOL) set after bonding, offset 40 = after disc + mint
    let mut acc = e.svm.get_account(&curve_of(&e.mint)).unwrap();
    acc.data[40..48].copy_from_slice(&math::BASE_SOL.to_le_bytes());
    e.svm.set_account(curve_of(&e.mint), acc).unwrap();
    assert_eq!((e.curve().base_sol, e.curve().reserves()), (math::BASE_SOL, r));
    e.check_books();
    let s = math::sell(&r, e.ring_tokens() / 3).unwrap();
    e.relay_ok(e.sell_ix(s.tokens_in, s.sol_out, recipient(3)));
    assert_eq!(e.curve().base_sol, 0);
    let who = e.relayer.insecure_clone();
    let b = e.boost_ok(&who, 50_000);
    assert_eq!(b.sol, math::BOOST_SOL);
    while e.ring_tokens() > 0 {
        let part = e.ring_tokens().min(90_000_000_000_000);
        e.relay_ok(e.sell_ix(part, 0, recipient(4)));
        e.check_books();
    }
}

#[test]
fn a_boost_takes_only_its_own_coins_accounts() {
    let mut e = Env::new();
    let (mine, other) = (e.mint, e.create("Other", "OTHER", ""));
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(1), Some(recipient(2))));
    e.after_bonding(60);
    let r = e.relayer.insecure_clone();
    for (at, account, needle) in [(0, curve_of(&other), "ConstraintSeeds"), (1, other, "ConstraintSeeds"), (2, token_vault_of(&other), "ConstraintTokenOwner")] {
        let mut ix = e.boost_ix();
        ix.accounts[at].pubkey = account;
        e.fails(&[ix], &[&r], needle);
    }
    // not bonded yet
    e.mint = other;
    e.fails(&[e.boost_ix()], &[&r], "NothingToBoost");
    e.mint = mine;
    e.check_books();
    e.boost_ok(&r, 60);
}

#[test]
fn metadata_is_written_and_locked() {
    let e = Env::new();
    let acc = e.svm.get_account(&metadata_of(&e.mint)).unwrap();
    assert_eq!(acc.owner, METADATA_PROGRAM);
    assert_eq!(acc.data.len(), METADATA_LEN);
    let d = &acc.data;
    assert_eq!(d[0], 4, "MetadataV1");
    assert_eq!(&d[1..33], curve_of(&e.mint).as_ref(), "update authority");
    assert_eq!(&d[33..65], e.mint.as_ref());
    let mut at = 65;
    let mut text = || {
        let n = u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        let t = String::from_utf8(d[at + 4..at + 4 + n].to_vec()).unwrap().trim_end_matches('\0').to_string();
        at += 4 + n;
        t
    };
    let (name, symbol, uri) = (text(), text(), text());
    assert_eq!((name.as_str(), symbol.as_str(), uri.as_str()), ("Ghost Ring", "GRING", "https://rings.run/c/1.json"));
    // Seller fee 0, no creators, primary sale not happened, immutable.
    assert_eq!(&d[at..at + 5], &[0, 0, 0, 0, 0]);
}

#[test]
fn fees_go_only_to_the_upgrade_authority() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(2 * SOL, 0, recipient(1), None));
    let owed = e.curve().fees_owed;
    assert_eq!(owed, 2 * SOL * FEE as u64 / 10_000);

    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.fails(&[e.claim_ix(&stranger.pubkey(), &stranger.pubkey())], &[&stranger], "NotUpgradeAuthority");

    let a = e.authority.insecure_clone();
    // claim into an existing acct, on devnet the fees can be less than a new acct's rent
    let to = Pubkey::new_unique();
    e.svm.airdrop(&to, 1_000_000_000).unwrap();
    let before = e.lamports(&to);
    e.ok(&[e.claim_ix(&a.pubkey(), &to)], &[&a]);
    assert_eq!(e.lamports(&to), before + owed);
    assert_eq!(e.curve().fees_owed, 0);
    e.out += owed;
    e.check_books();
    e.fails(&[e.claim_ix(&a.pubkey(), &to)], &[&a], "NothingOwed");
}

#[cfg(feature = "devnet")]
#[test]
fn the_upgrade_authority_closes_a_coin_for_good() {
    let mut e = Env::new();
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(1), Some(recipient(2))));
    assert!(e.curve().bonded);
    let mint = e.mint;
    let accounts = [curve_of(&mint), vault_of(&mint), token_vault_of(&mint)];
    let worth: u64 = accounts.iter().map(|k| e.lamports(k)).sum();
    let (vault, burned, held) = (e.lamports(&vault_of(&mint)), e.tokens(&token_vault_of(&mint)), e.ring_tokens());

    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.fails(&[e.close_ix(&stranger.pubkey(), &mint, &stranger.pubkey())], &[&stranger], "NotUpgradeAuthority");
    let a = e.authority.insecure_clone();
    for k in accounts {
        e.fails(&[e.close_ix(&a.pubkey(), &mint, &k)], &[&a], "ConstraintRaw");
    }

    let to = Pubkey::new_unique();
    e.ok(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a]);
    assert_eq!(e.lamports(&to), worth);
    for k in accounts {
        assert!(e.svm.get_account(&k).is_none_or(|acc| acc.lamports == 0 && acc.data.is_empty()), "{k} is left");
    }
    // ring tokens stay where they are, there's just nothing left to trade them on
    assert_eq!(burned + held, math::TOTAL_SUPPLY);
    assert_eq!((e.mint_account().supply, e.ring_tokens()), (held, held));
    e.relay_fails(e.buy_ix(SOL, 0, recipient(3), None), "AccountNotInitialized");
    e.relay_fails(e.sell_ix(held, 0, recipient(4)), "AccountNotInitialized");
    e.fails(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a], "AccountNotInitialized");

    // books for the other coins still add up
    e.out += vault;
    e.mint = e.create("After", "AFTER", "");
    e.relay_ok(e.buy_ix(SOL, 0, recipient(5), None));
    e.check_books();
}

#[cfg(feature = "devnet")]
#[test]
fn a_curve_an_earlier_program_made_closes_too() {
    let mut e = Env::new();
    let mint = e.mint;
    let mut acc = e.svm.get_account(&curve_of(&mint)).unwrap();
    acc.data.resize(157, 7);
    acc.lamports = e.svm.minimum_balance_for_rent_exemption(157);
    e.svm.set_account(curve_of(&mint), acc).unwrap();
    let worth: u64 = [curve_of(&mint), vault_of(&mint), token_vault_of(&mint)].iter().map(|k| e.lamports(k)).sum();
    let (a, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
    e.ok(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a]);
    assert_eq!(e.lamports(&to), worth);
    assert_eq!(e.mint_account().supply, 0);
}

#[cfg(not(feature = "devnet"))]
#[test]
fn the_full_size_build_closes_nothing() {
    let mut e = Env::new();
    let a = e.authority.insecure_clone();
    // close_curve's discriminator, sha256("global:close_curve")[..8]
    let ix = Instruction::new_with_bytes(rings_curve::ID, &[228, 177, 198, 182, 76, 121, 111, 104], vec![AccountMeta::new(a.pubkey(), true)]);
    e.fails(&[ix], &[&a], "InstructionFallbackNotFound");
}

#[test]
fn relay_fees_pay_the_relayer_out_of_the_trade() {
    let mut e = Env::new();
    let fee = 10_000;
    e.relay_fee = fee;
    let relayer = e.relayer.pubkey();
    let before = e.lamports(&relayer);
    let q = math::buy(&e.curve().reserves(), SOL - fee).unwrap();
    let m = e.trade_ok(e.buy_ix(SOL, q.tokens_out, recipient(1), None));
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    // relayer gets the relay fee and pays for the sig
    assert_eq!(e.lamports(&relayer), before + fee - SIG_FEE);
    assert_eq!(e.curve().sol_reserve, q.net);
    e.check_books();

    // on a sell the fee comes out of the proceeds and min_sol_out is checked against what's left
    let s = math::sell(&e.curve().reserves(), q.tokens_out).unwrap();
    e.relay_fails(e.sell_ix(q.tokens_out, s.sol_out - fee + 1, recipient(2)), "Slippage");
    let before = e.lamports(&relayer);
    let m = e.trade_ok(e.sell_ix(q.tokens_out, s.sol_out - fee, recipient(2)));
    assert_eq!(deposits(&m), vec![(s.sol_out - fee, owner(2))]);
    assert_eq!(e.lamports(&relayer), before + fee - SIG_FEE);
    e.check_books();

    // over the cap, or all of what the trade moves
    e.relay_fee = MAX_RELAY_FEE + 1;
    e.relay_fails(e.buy_ix(SOL, 0, recipient(3), None), "BadRelayFee");
    e.relay_fee = 5_000;
    e.relay_fails(e.buy_ix(5_000, 0, recipient(3), None), "BadRelayFee");
    e.relay_fee = 0;
    e.relay_ok(e.buy_ix(SOL, 0, recipient(3), None));
    // 10k tokens only sell for ~300k lamports (full build), less than the fee asked
    let tiny = 10_000_000_000;
    assert!(math::sell(&e.curve().reserves(), tiny).unwrap().sol_out < MAX_RELAY_FEE);
    e.relay_fee = MAX_RELAY_FEE;
    e.relay_fails(e.sell_ix(tiny, 0, recipient(4)), "BadRelayFee");
    e.relay_fee = MAX_RELAY_FEE;
    e.trade_ok(e.sell_ix(e.ring_tokens(), 0, recipient(4)));
    e.check_books();
}

#[test]
fn exits_pay_the_wallet_the_proof_names_and_the_relayer() {
    let mut e = Env::new();
    let (to, other) = (Pubkey::new_unique(), Pubkey::new_unique());
    let fee = 10_000;
    let relayer = e.relayer.pubkey();
    let (relayer_before, ring_before) = (e.lamports(&relayer), e.ring_sol());
    e.relay_ok(e.exit_ix(to, SOL, fee));
    assert_eq!(e.lamports(&to), SOL - fee);
    assert_eq!(e.lamports(&exit_vault_of(&to)), 0);
    assert_eq!(e.ring_sol(), ring_before - SOL);
    assert_eq!(e.lamports(&relayer), relayer_before + fee - SIG_FEE);
    // Relayer can't swap in another wallet: `to` has to match the proof's exit vault, and the other vault recieves nothing
    let mut ix = e.exit_ix(to, SOL, fee);
    ix.accounts[1].pubkey = other;
    e.relay_fails(ix, "ConstraintSeeds");
    let mut ix = e.exit_ix(to, SOL, fee);
    ix.accounts[1].pubkey = other;
    ix.accounts[2].pubkey = exit_vault_of(&other);
    e.relay_fails(ix, "BadPayment");
    // fee under the cap and below the amount
    e.relay_fails(e.exit_ix(to, SOL, MAX_RELAY_FEE + 1), "BadRelayFee");
    e.relay_fails(e.exit_ix(to, fee, fee), "BadRelayFee");
    // only a ring transfer into this wallet's own exit vault
    e.relay_fails(e.exit_with(to, e.sol_payment(SOL), fee), "BadPayment");
    for data in [vec![], vec![RING_DEPOSIT], vec![20], vec![21], vec![24]] {
        e.relay_fails(e.exit_with(to, Payment { data, ..e.sol_payment_to(SOL, exit_vault_of(&to)) }, fee), "BadPayment");
    }
    let mut ix = e.exit_ix(to, SOL, fee);
    ix.accounts[PAY_EXIT + 4].pubkey = Pubkey::new_unique();
    e.relay_fails(ix, "BadRingCall");
    // no relay fee, the wallet gets all of it
    e.relay_ok(e.exit_ix(other, SOL / 2, 0));
    assert_eq!(e.lamports(&other), SOL / 2);
    assert_eq!(e.ring_sol(), ring_before - SOL - SOL / 2);
}

#[test]
fn an_exit_runs_from_a_transaction_and_never_inside_another_program() {
    let mut e = Env::new();
    let (to, ring) = (Pubkey::new_unique(), e.ring_sol());
    let through = |ix: &Instruction| {
        let accounts = [vec![AccountMeta::new_readonly(ix.program_id, false)], ix.accounts.clone()].concat();
        Instruction::new_with_bytes(CALLER, &ix.data, accounts)
    };
    let exit = e.exit_ix(to, SOL, 10_000);
    e.relay_fails(through(&exit), "CalledByProgram");
    assert_eq!((e.lamports(&to), e.ring_sol()), (0, ring));
    // a top-up is an exit too
    let relayer = e.relayer.pubkey();
    let top_up = e.exit_with(relayer, e.sol_payment_to(10_000, exit_vault_of(&relayer)), 0);
    e.relay_fails(through(&top_up), "CalledByProgram");
    // next to a cpi'd ix its still the tx's own top-level call
    e.relay_ok(e.buy_ix(150 * SOL, 0, recipient(1), Some(recipient(2))));
    e.after_bonding(60);
    let boost = e.boost_ix();
    let r = e.relayer.insecure_clone();
    let before = e.curve().pool_tokens;
    e.ok(&[through(&boost), exit], &[&r]);
    assert!(e.curve().pool_tokens < before);
    assert_eq!(e.lamports(&to), SOL - 10_000);
}

#[test]
fn a_top_up_is_an_exit_of_the_relay_cost_to_the_relayer() {
    let mut e = Env::new();
    let relayer = e.relayer.pubkey();
    let fee = 10_000;
    let (relayer_before, ring_before) = (e.lamports(&relayer), e.ring_sol());
    // Spent notes become ring notes, only the relayer's cost leaves (through its own exit vault).
    e.relay_ok(e.exit_with(relayer, e.sol_payment_to(fee, exit_vault_of(&relayer)), 0));
    assert_eq!(e.lamports(&relayer), relayer_before + fee - SIG_FEE);
    assert_eq!(e.lamports(&exit_vault_of(&relayer)), 0);
    assert_eq!(e.ring_sol(), ring_before - fee);
    // and the new notes still can't be made outside the ring
    let p = e.transfer(&[Leg::Sol(fee, exit_vault_of(&relayer))], &leaving());
    e.relay_fails(e.exit_with(relayer, p, 0), "NoteOutsideRing");
}

#[test]
fn another_curves_accounts_are_refused() {
    let mut e = Env::new();
    let mine = e.mint;
    let other = e.create("Other", "OTHER", "");
    // the other coin's sol vault, token vault or ring token acct in place of ours
    let mut ix = e.buy_ix(SOL, 0, recipient(1), None);
    ix.accounts[2].pubkey = vault_of(&other);
    e.relay_fails(ix, "ConstraintSeeds");
    let mut ix = e.buy_ix(SOL, 0, recipient(1), None);
    ix.accounts[3].pubkey = token_vault_of(&other);
    refused(e.relay(ix), "ConstraintTokenOwner");
    let mut ix = e.buy_ix(SOL, 0, recipient(1), None);
    ix.accounts[6].pubkey = ring_tokens(&other);
    refused(e.relay(ix), "not associated with this Mint");
    // paying into its vault pays nothing here, and tokens paid into its token acct leave the ring
    e.mint = other;
    e.relay_ok(e.buy_ix(SOL, 0, recipient(2), None));
    let theirs = e.ring_tokens();
    e.mint = mine;
    let mut ix = e.buy_ix(SOL, 0, recipient(1), None);
    ix.accounts[PAY + 6].pubkey = vault_of(&other);
    e.relay_fails(ix, "BadPayment");
    let p = e.transfer(&[Leg::Tokens(theirs, other, token_vault_of(&other))], &notes());
    e.relay_fails(e.sell_with(p, 0, recipient(1)), "TokensStayInRing");
    assert_eq!(e.curve().trades, 0);
}

#[test]
fn payments_are_only_ring_transfers_into_this_curve() {
    let mut e = Env::new();
    // a deposit, any other pool ix or empty data never runs as a payment
    for data in [vec![], vec![RING_DEPOSIT], vec![15], vec![16], vec![20], vec![21], vec![24]] {
        let buy = e.buy_with(Payment { data: data.clone(), ..e.sol_payment(SOL) }, 0, recipient(1), None);
        e.relay_fails(buy, "BadPayment");
        let sell = e.sell_with(Payment { data, ..e.token_payment(1) }, 0, recipient(1));
        e.relay_fails(sell, "BadPayment");
    }
    // nothing paid, or SOL paid into a sell
    e.relay_fails(e.buy_ix(0, 0, recipient(1), None), "BadPayment");
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let held = e.ring_tokens();
    e.relay_fails(e.sell_with(e.sol_payment(SOL), 0, recipient(2)), "BadPayment");
    e.relay_fails(e.sell_ix(0, 0, recipient(2)), "BadPayment");
    // an exit's payment doesn't pay for a trade
    let to = Pubkey::new_unique();
    e.relay_fails(e.buy_with(e.sol_payment_to(SOL, exit_vault_of(&to)), 0, recipient(2), None), "BadPayment");
    // Ring config in its own slot of the payment, exactly once
    let mut ix = e.buy_ix(SOL, 0, recipient(2), None);
    ix.accounts.swap(PAY + 3, PAY + 4);
    e.relay_fails(ix, "BadRingCall");
    let mut ix = e.buy_ix(SOL, 0, recipient(2), None);
    ix.accounts[PAY + 4].pubkey = Pubkey::new_unique();
    e.relay_fails(ix, "BadRingCall");
    let mut ix = e.sell_ix(held, 0, recipient(2));
    ix.accounts.push(AccountMeta::new_readonly(RING_CONFIG, false));
    e.relay_fails(ix, "BadRingCall");
    // pool program, our ring config and our config are pinned
    for at in [7, 8, 11] {
        let mut ix = e.buy_ix(SOL, 0, recipient(2), None);
        ix.accounts[at].pubkey = Pubkey::new_unique();
        refused(e.relay(ix), if at == 11 { "AccountNotInitialized" } else { "ConstraintAddress" });
    }
    assert_eq!(e.curve().trades, 1);
    e.check_books();
}

#[test]
fn no_call_takes_a_wallets_deposit() {
    let mut e = Env::new();
    let member = Keypair::new();
    e.svm.airdrop(&member.pubkey(), 10 * SOL).unwrap();
    let ring = e.ring_sol();
    // a SOL ring deposit in the pool's wire format, as if the program would pass it on signed as the ring
    let to = recipient(9);
    let mut deposit = vec![RING_DEPOSIT, 1, 0, 1, 0];
    let len = (to.ciphertext.len() as u16).to_le_bytes();
    for part in [&to.view_tag[..], &to.owner_utxo_hash, &SOL.to_le_bytes(), &to.ring_data_hash, &to.tx_viewing_pk, &to.salt, &len, &to.ciphertext] {
        deposit.extend_from_slice(part);
    }
    let metas = vec![
        AccountMeta::new_readonly(POOL_PROGRAM, false),
        AccountMeta::new(e.tree, false),
        AccountMeta::new(member.pubkey(), true),
        AccountMeta::new_readonly(RING_CONFIG, false),
        AccountMeta::new_readonly(POOL_PROGRAM, false),
        AccountMeta::new_readonly(Pubkey::default(), false),
        AccountMeta::new(e.pool_sol, false),
    ];
    let call = [&solana_sha256_hasher::hash(b"global:enter").to_bytes()[..8], &(deposit.len() as u32).to_le_bytes(), &deposit].concat();
    e.fails(&[Instruction::new_with_bytes(rings_curve::ID, &call, metas)], &[&member], "InstructionFallbackNotFound");
    assert_eq!((e.ring_sol(), e.lamports(&member.pubkey())), (ring, 10 * SOL - SIG_FEE));
}

#[test]
fn only_the_upgrade_authority_creates_the_ring() {
    let mut e = Env::new();
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    e.fails(&[e.init_ring_ix(&stranger.pubkey(), &stranger.pubkey())], &[&stranger], "NotUpgradeAuthority");
    let (r, a) = (e.relayer.insecure_clone(), e.authority.insecure_clone());
    e.ok(&[e.init_ring_ix(&r.pubkey(), &a.pubkey())], &[&r, &a]);
    let ring = e.svm.get_account(&RING_CONFIG).unwrap();
    assert_eq!((ring.owner, ring.data.len()), (POOL_PROGRAM, 69));
    assert_eq!(&ring.data[1..33], rings_curve::ID.as_ref());
    assert_eq!(&ring.data[33..65], a.pubkey().as_ref());
    refused(e.send(&[e.init_ring_ix(&r.pubkey(), &a.pubkey())], &[&r, &a]), "already in use");
}

/// 60 rounds of random buys/sells by 6 traders, all through the relayer, then everyone sells what they can.
/// returns the dust that's too small to sell
fn traders_walk(e: &mut Env, relay_fees: bool) -> u64 {
    let mut held = [0u64; 6];
    // TODO: same xorshift as in stakes_trades_and_payouts_in_any_order_keep_the_books, pull it into a helper
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..60 {
        let t = (next() % 6) as usize;
        e.relay_fee = if relay_fees { next() % 20_000 } else { 0 };
        if held[t] > 0 && next() % 3 == 0 {
            let n = 1 + next() % held[t];
            let Ok(s) = math::sell(&e.curve().reserves(), n) else { continue };
            if s.sol_out <= e.relay_fee {
                continue;
            }
            let m = e.trade_ok(e.sell_ix(n, 0, recipient(t as u8)));
            assert_eq!(deposits(&m), vec![(s.sol_out - e.relay_fee, owner(t as u8))]);
            held[t] -= n;
        } else {
            let sol = SOL / 10 + next() % (SOL / 2);
            let q = math::buy(&e.curve().reserves(), sol - e.relay_fee).unwrap();
            let m = e.trade_ok(e.buy_ix(sol, 0, recipient(t as u8), None));
            assert_eq!(deposits(&m), vec![(q.tokens_out, owner(t as u8))]);
            held[t] += q.tokens_out;
        }
        e.check_books();
    }
    e.relay_fee = 0;
    let mut dust = 0;
    for (t, h) in held.into_iter().enumerate() {
        if h > 0 && math::sell(&e.curve().reserves(), h).is_err() {
            dust += h;
        } else if h > 0 {
            e.trade_ok(e.sell_ix(h, 0, recipient(t as u8)));
        }
    }
    assert_eq!(e.ring_tokens(), dust);
    e.check_books();
    dust
}

#[test]
fn many_traders_then_everyone_sells_back() {
    let mut e = Env::new();
    assert_eq!(traders_walk(&mut e, false), 0);
    let c = e.curve();
    assert_eq!(c.tokens_for_sale, math::CURVE_TOKENS);
    assert!(c.sol_reserve < 100_000, "{}", c.sol_reserve);
}

#[test]
fn many_traders_paying_relay_fees_then_everyone_sells_back() {
    let mut e = Env::new();
    let dust = traders_walk(&mut e, true);
    let c = e.curve();
    assert_eq!(c.tokens_for_sale + dust, math::CURVE_TOKENS);
    assert!(c.fees_owed > 0 && e.out > 0);
}

#[test]
fn a_coin_can_be_bought_in_the_transaction_that_creates_it() {
    let mut e = Env::new();
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    e.mint = mint.pubkey();
    let create = e.create_ix(&mint.pubkey(), "Dev", "DEV", "", e.creation_payment(&mint.pubkey()));
    let open = e.open_ring_tokens_ix(&mint.pubkey());
    let buy = e.buy_ix(SOL / 2, 0, recipient(1), None);
    e.ok(&[create, open, buy], &[&r, &mint]);
    e.book_coin(mint.pubkey());
    assert!(e.ring_tokens() > 16_000_000_000_000);
    assert_eq!(e.curve().fees_owed, SOL / 2 * FEE as u64 / 10_000);
    e.check_books();
}

#[test]
fn compute_units_leave_room_for_the_pool() {
    let mut e = Env::new();
    // fixed mints every run: each bump the pda search tries costs 1,500 CU
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new_from_array([5; 32]));
    let launch = Launch { opening: Opening { fee_bps: 5_000, seconds: 86_400 }, ..holders() };
    let ix = e.launch_ix(&mint.pubkey(), "Units", "UNITS", "https://rings.run/c/2.json", e.creation_payment(&mint.pubkey()), launch);
    let open = e.open_ring_tokens_ix(&mint.pubkey());
    let create = e.ok(&[ix], &[&r, &mint]).compute_units_consumed;
    e.ok(&[open], &[&r]);
    let first_mint = Keypair::new_from_array([6; 32]);
    let first = e.create_and_buy_ix(&first_mint.pubkey(), SOL, recipient(5), e.first_buy_payment(&first_mint.pubkey(), SOL, &recipient(5)), launch);
    let first = e.ok(&[first], &[&r, &first_mint]).compute_units_consumed;
    e.mint = mint.pubkey();
    e.after_creation(1);
    e.relay_fee = 10_000;
    let buy = e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None)).compute_units_consumed;
    let sell = e.relay_ok(e.sell_ix(e.ring_tokens(), 0, recipient(2))).compute_units_consumed;
    let bond = e.relay_ok(e.buy_ix(200 * SOL, 0, recipient(3), Some(recipient(4)))).compute_units_consumed;
    let exit = e.relay_ok(e.exit_ix(Pubkey::new_from_array([0xe7; 32]), SOL, 10_000)).compute_units_consumed;
    e.after_bonding(math::BOOST_SECONDS);
    let boost = e.ok(&[e.boost_ix()], &[&r]).compute_units_consumed;
    // NOTE: mock pool numbers, the real pool's own cost comes on top of these
    println!("compute units with the mock pool: create {create}, create with a first buy {first}, buy {buy}, sell {sell}, bonding buy {bond}, exit {exit}; boost {boost}");
    assert!(create < 140_000 && first < 190_000 && buy < 70_000 && sell < 70_000 && bond < 85_000 && exit < 35_000 && boost < 35_000);
}

#[test]
fn a_creators_first_buy_pays_the_coins_own_fee_whatever_the_opening() {
    let mut e = Env::new();
    let opening = Opening { fee_bps: 5_000, seconds: 3_600 };
    let mut r = math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::start() };
    let q = math::buy(&r, SOL / 2).unwrap();
    assert_eq!((q.sol_in, q.fee), (SOL / 2, (SOL / 2 * REWARDS_FEE as u64).div_ceil(10_000)));
    r.apply_buy(&q).unwrap();
    let m = e.create_buying(SOL / 2, Launch { opening, ..floor() });
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    let c = e.curve();
    let reward = math::rewards_part(q.fee, REWARDS_FEE);
    assert_eq!((c.sol_reserve, c.fees_owed, c.tail.rewards.held, c.trades), (q.net, q.fee - reward, reward, 1));
    assert_eq!((c.fee_bps, c.tail.opening), (REWARDS_FEE, opening));
    assert_eq!(e.ring_tokens(), q.tokens_out);
    // created, opening, floor, then the buy
    let logged = events(&m);
    assert_eq!(logged.len(), 4);
    assert_eq!(logged[1], OpeningSet { mint: e.mint, fee_bps: 5_000, seconds: 3_600 }.data());
    let trade = TradeEvent {
        mint: e.mint,
        buy: true,
        pool: false,
        sol: SOL / 2,
        tokens: q.tokens_out,
        fee: q.fee,
        relay_fee: 0,
        sol_reserve: q.net,
        tokens_for_sale: math::CURVE_TOKENS - q.tokens_out,
        pool_tokens: 0,
        market_cap: r.market_cap(math::TOTAL_SUPPLY),
        time: c.created_at,
        base_sol: math::BASE_SOL,
        reward,
    };
    assert_eq!(logged[3], trade.data());
    e.check_books();
    // every trade after it pays the opening fee from that same second, selling the creator's tokens included
    e.buy_paying(SOL / 10, 5_000);
    let got = e.buy_paying(SOL / 10, 5_000);
    e.sell_paying(got, 5_000);
    e.sell_paying(q.tokens_out / 2, 5_000);
    e.after_creation(3_600);
    e.sell_at_own_fee(q.tokens_out / 4);
}

#[test]
fn a_first_buy_without_an_opening_is_a_plain_buy() {
    let mut e = Env::new();
    let q = math::buy(&math::Reserves::start(), 3 * SOL).unwrap();
    let m = e.create_buying(3 * SOL, Opening::default());
    assert_eq!(events(&m).len(), 2);
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    assert_eq!((e.curve().fees_owed, e.curve().tail.opening), (q.fee, Opening::default()));
    e.check_books();
    e.sell_at_own_fee(q.tokens_out / 2);
}

#[test]
fn a_first_buy_signs_its_amount_and_where_it_goes() {
    let mut e = Env::new();
    let buy = SOL / 2;
    let none = Opening::default();
    // amount or recipient not what the payment signed
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy - 1, recipient(1), e.first_buy_payment(m, buy, &recipient(1)), none), "TermsNotSigned");
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy, recipient(2), e.first_buy_payment(m, buy, &recipient(1)), none), "TermsNotSigned");
    for to in altered(&recipient(1)) {
        e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy, to.clone(), e.first_buy_payment(m, buy, &recipient(1)), none), "TermsNotSigned");
    }
    // a payment signing nothing, or plain buy terms
    let unsigned = |e: &Env, m: &Pubkey| e.sol_payment_to(e.creation_cost() + e.vault_rent() + buy, vault_of(m));
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy, recipient(1), unsigned(e, m), none), "TermsNotSigned");
    let as_buy = |e: &Env, m: &Pubkey| unsigned(e, m).signing(terms(BUY_TERMS, m, &e.tree, buy, &recipient(1), None));
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy, recipient(1), as_buy(e, m), none), "TermsNotSigned");
    // wrong tree
    let tree = |e: &Env, m: &Pubkey| unsigned(e, m).signing(terms(CREATE_BUY_TERMS, m, &Pubkey::new_unique(), buy, &recipient(1), None));
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, buy, recipient(1), tree(e, m), none), "TermsNotSigned");
    // a first buy's payment (or any signed one) sent as a plain create: its lamports would end up with the relayer
    e.create_buying_fails(|e, m| e.create_ix(m, "N", "N", "", e.first_buy_payment(m, buy, &recipient(1))), "BadPayment");
    e.create_buying_fails(|e, m| e.create_ix(m, "N", "N", "", as_buy(e, m)), "BadPayment");
    // unsigned, the same payment still makes a plain coin
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    e.ok(&[e.create_ix(&mint.pubkey(), "N", "N", "", unsigned(&e, &mint.pubkey()))], &[&r, &mint]);
}

#[test]
fn a_first_buy_must_be_paid_for_and_buy_something() {
    let mut e = Env::new();
    let none = Opening::default();
    // program wants the vault rent + the buy at least, the relay checks the rest covers the creation (same as `create`)
    let short = |e: &Env, m: &Pubkey, buy: u64| {
        let p = e.sol_payment_to(e.vault_rent() + buy - 1, vault_of(m));
        p.signing(terms(CREATE_BUY_TERMS, m, &e.tree, buy, &recipient(1), None))
    };
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), short(e, m, SOL), none), "BadPayment");
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, 0, recipient(1), e.first_buy_payment(m, 0, &recipient(1)), none), "TooSmall");
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, 1, recipient(1), e.first_buy_payment(m, 1, &recipient(1)), none), "TooSmall");
    // create's own limits still hold
    let opening = Opening { fee_bps: FEE, seconds: 60 };
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), e.first_buy_payment(m, SOL, &recipient(1)), opening), "BadOpening");
}

#[test]
fn a_first_buy_cant_fill_the_curve() {
    let mut e = Env::new();
    // the curve fills at 88.58 SOL of reserve
    let fills = |e: &Env, m: &Pubkey| e.create_and_buy_ix(m, 90 * SOL, recipient(1), e.first_buy_payment(m, 90 * SOL, &recipient(1)), Opening::default());
    e.create_buying_fails(fills, "FirstBuyFills");
    e.create_buying(85 * SOL, Launch { opening: Opening { fee_bps: 9_900, seconds: 86_400 }, ..floor() });
    let c = e.curve();
    let fee = (85 * SOL * REWARDS_FEE as u64).div_ceil(10_000);
    assert!(!c.bonded && c.tokens_for_sale < math::CURVE_TOKENS / 50 && c.fees_owed + c.tail.rewards.held == fee);
    e.check_books();
    // rest of the curve is open to anyone at the opening fee, then the pool at the coin's own
    e.buy_paying(500 * SOL, 9_900);
    assert!(e.curve().bonded);
    e.buy_paying(SOL, REWARDS_FEE);
}

// rewards

#[test]
fn a_coin_with_rewards_pays_one_and_a_half_percent_and_keeps_its_part_apart() {
    for launch in [holders(), creator(Pubkey::new_unique()), floor(), loans()] {
        let mut e = Env::new();
        let (mint, m) = e.create_launch("Rewards", "RWD", "", launch);
        e.mint = mint;
        let c = e.curve();
        assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key, c.tail.opening), (REWARDS_FEE, launch.payee.kind, launch.payee.key, Opening::default()));
        assert_eq!(e.svm.get_account(&curve_of(&mint)).unwrap().data.len(), 244);
        let logged = events(&m);
        assert_eq!(logged.len(), 2);
        assert_eq!(logged[1], RewardsSet { mint, kind: launch.payee.kind, key: launch.payee.key }.data());
        // 0.8% of the trade to the platform, 0.7% to rewards
        e.buy_paying(SOL, REWARDS_FEE);
        let c = e.curve();
        assert_eq!((c.fees_owed, c.tail.rewards.held), (8 * SOL / 1_000, 7 * SOL / 1_000));
        // sells too, and in the pool after the curve
        let got = e.buy_paying(5 * SOL, REWARDS_FEE);
        e.sell_paying(got / 2, REWARDS_FEE);
        e.buy_paying(150 * SOL, REWARDS_FEE);
        assert!(e.curve().bonded);
        let who = e.relayer.insecure_clone();
        e.boost_ok(&who, 300);
        let got = e.buy_paying(SOL, REWARDS_FEE);
        e.sell_paying(got, REWARDS_FEE);
        // the platform's claim takes its fees and leaves the rewards alone
        let (a, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
        e.svm.airdrop(&to, 1_000_000_000).unwrap();
        let (owed, held) = (e.curve().fees_owed, e.curve().tail.rewards.held);
        e.ok(&[e.claim_ix(&a.pubkey(), &to)], &[&a]);
        assert_eq!((e.lamports(&to), e.curve().tail.rewards.held), (1_000_000_000 + owed, held));
        e.out += owed;
        e.check_books();
    }
}

#[test]
fn a_rewards_coins_opening_starts_over_its_fee_and_its_extra_goes_to_the_rewards() {
    for launch in [holders(), creator(Pubkey::new_unique()), floor(), loans()] {
        let mut e = Env::new();
        let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
        let opens = |fee_bps| Launch { opening: Opening { fee_bps, seconds: 60 }, ..launch };
        for fee_bps in [FEE + 1, REWARDS_FEE] {
            let ix = e.launch_ix(&mint.pubkey(), "Refused", "NO", "", e.launch_payment(&mint.pubkey(), &opens(fee_bps)), opens(fee_bps));
            e.fails(&[ix], &[&r, &mint], "BadOpening");
        }
        e.mint = e.create_launch("Allowed", "YES", "", opens(REWARDS_FEE + 1)).0;
        e.buy_paying(SOL, REWARDS_FEE + 1);
        let (mint, m) = e.create_launch("Opens", "OPENS", "", opens(5_000));
        e.mint = mint;
        let logged = events(&m);
        assert_eq!(logged.len(), 3);
        assert_eq!(logged[1], OpeningSet { mint, fee_bps: 5_000, seconds: 60 }.data());
        assert_eq!(logged[2], RewardsSet { mint, kind: launch.payee.kind, key: launch.payee.key }.data());
        // platform keeps 0.8% of the trade whatever the fee, all the rest goes w/ the rewards
        let got = e.buy_paying(SOL, 5_000);
        let c = e.curve();
        assert_eq!((c.tail.opening, c.fees_owed, c.tail.rewards.held), (Opening { fee_bps: 5_000, seconds: 60 }, 8 * SOL / 1_000, SOL / 2 - 8 * SOL / 1_000));
        e.after_creation(60);
        e.sell_paying(got, REWARDS_FEE);
    }
}

#[test]
fn a_creator_floor_or_loans_coin_adds_one_to_three_percent_and_all_of_it_goes_with_the_rewards() {
    for (bps, launch) in [(100, creator(Pubkey::new_unique())), (200, floor()), (300, creator(Pubkey::new_unique())), (300, floor()), (100, loans()), (300, loans())] {
        let launch = extra(bps, launch);
        let fee_bps = REWARDS_FEE + bps;
        let mut e = Env::new();
        let (mint, m) = e.create_launch("Extra", "XTRA", "", launch);
        e.mint = mint;
        let c = e.curve();
        assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key), (fee_bps, launch.payee.kind, launch.payee.key));
        assert_eq!(e.svm.get_account(&curve_of(&mint)).unwrap().data.len(), 244);
        assert_eq!(events(&m)[1], RewardsSet { mint, kind: launch.payee.kind, key: launch.payee.key }.data());
        // platform still 0.8% of the trade, the payee the 0.7% plus the extra
        e.buy_paying(SOL, fee_bps);
        let c = e.curve();
        assert_eq!((c.fees_owed, c.tail.rewards.held), (8 * SOL / 1_000, (70 + bps as u64) * SOL / 10_000));
        // same on sells, and in the pool once bonded
        let got = e.buy_paying(5 * SOL, fee_bps);
        e.sell_paying(got / 2, fee_bps);
        e.buy_paying(150 * SOL, fee_bps);
        assert!(e.curve().bonded);
        let who = e.relayer.insecure_clone();
        e.boost_ok(&who, 300);
        let more = e.buy_paying(SOL, fee_bps);
        e.sell_paying(more, fee_bps);
        if launch.payee.kind == FLOOR {
            let mut last = (e.curve().tail.rewards.held, e.mint_account().supply);
            e.hand_in_ok(got / 4);
            floor_held_up(&e, &mut last);
        }
        if launch.payee.kind == LOANS {
            let (mut last, key) = ((e.curve().tail.rewards.held, e.mint_account().supply), Keypair::new());
            e.borrow_ok(got / 4, &key);
            lending_held_up(&e, &mut last);
        }
        let (a, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
        e.svm.airdrop(&to, 1_000_000_000).unwrap();
        let (owed, held) = (e.curve().fees_owed, e.curve().tail.rewards.held);
        e.ok(&[e.claim_ix(&a.pubkey(), &to)], &[&a]);
        assert_eq!((e.lamports(&to), e.curve().tail.rewards.held), (1_000_000_000 + owed, held));
        e.out += owed;
        e.check_books();
    }
}

#[test]
fn an_extra_fee_is_whole_percents_upto_three_and_never_on_a_holders_coin() {
    let mut e = Env::new();
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    let m = mint.pubkey();
    for l in [extra(100, holders()), extra(300, holders()), extra(50, floor()), extra(150, creator(Pubkey::new_unique())), extra(400, floor()), extra(250, loans()), extra(u16::MAX, creator(Pubkey::new_unique()))] {
        e.fails(&[e.launch_ix(&m, "X", "X", "", e.launch_payment(&m, &l), l)], &[&r, &mint], "BadExtraFee");
    }
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), e.first_buy_payment(m, SOL, &recipient(1)), extra(200, holders())), "BadExtraFee");
    // w/o a payee there's no kind to put it after, a 0 kind doesn't decode
    let mut ix = e.create_ix(&m, "N", "N", "", e.creation_payment(&m));
    ix.data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 100, 0]);
    e.fails(&[ix], &[&r, &mint], "InstructionDidNotDeserialize");
    // an opening starts over the whole fee, extra included
    let opens = |fee_bps| Launch { opening: Opening { fee_bps, seconds: 60 }, ..extra(200, floor()) };
    let ix = e.launch_ix(&m, "X", "X", "", e.launch_payment(&m, &opens(REWARDS_FEE + 200)), opens(REWARDS_FEE + 200));
    e.fails(&[ix], &[&r, &mint], "BadOpening");
    e.mint = e.create_launch("Opens", "OPENS", "", opens(REWARDS_FEE + 201)).0;
    let got = e.buy_paying(SOL, REWARDS_FEE + 201);
    e.after_creation(60);
    e.sell_paying(got, REWARDS_FEE + 200);
    e.check_books();
}

#[test]
fn a_first_buy_pays_the_extra_too_and_its_the_creators() {
    let mut e = Env::new();
    let key = Pubkey::new_unique();
    let fee_bps = REWARDS_FEE + 300;
    let q = math::buy(&math::Reserves { fee_bps, ..math::Reserves::start() }, SOL).unwrap();
    let part = math::rewards_part(q.fee, fee_bps);
    e.create_buying(SOL, extra(300, creator(key)));
    let c = e.curve();
    assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key), (fee_bps, CREATOR, key));
    assert_eq!((c.fees_owed, c.tail.rewards.held, part), (q.fee - part, part, 37 * SOL / 1_000));
    e.check_books();
    // and on a floor coin it's the floor's
    e.create_buying(SOL, extra(100, floor()));
    let q = math::buy(&math::Reserves { fee_bps: REWARDS_FEE + 100, ..math::Reserves::start() }, SOL).unwrap();
    let c = e.curve();
    assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.held), (REWARDS_FEE + 100, FLOOR, math::rewards_part(q.fee, REWARDS_FEE + 100)));
    e.check_books();
}

#[test]
fn a_launch_is_sent_only_as_far_as_it_is_set() {
    let bytes = |l: Launch| {
        let mut v = vec![];
        l.serialize(&mut v).unwrap();
        v
    };
    let key = Pubkey::new_unique();
    assert_eq!(bytes(Launch::default()), Vec::<u8>::new());
    assert_eq!(bytes(Opening { fee_bps: 2_500, seconds: 300 }.into()), vec![0xc4, 0x09, 0x2c, 0x01, 0, 0]);
    assert_eq!(bytes(holders()), vec![0, 0, 0, 0, 0, 0, HOLDERS]);
    assert_eq!(bytes(creator(key)), [&[0, 0, 0, 0, 0, 0, CREATOR][..], key.as_ref()].concat());
    assert_eq!(bytes(floor()), vec![0, 0, 0, 0, 0, 0, FLOOR]);
    assert_eq!(bytes(extra(200, floor())), vec![0, 0, 0, 0, 0, 0, FLOOR, 200, 0]);
    assert_eq!(bytes(extra(300, creator(key))), [&[0, 0, 0, 0, 0, 0, CREATOR][..], key.as_ref(), &[0x2c, 0x01]].concat());
    assert_eq!(bytes(loans()), vec![0, 0, 0, 0, 0, 0, LOANS]);
    assert_eq!(bytes(extra(100, loans())), vec![0, 0, 0, 0, 0, 0, LOANS, 100, 0]);
    for l in [Launch::default(), holders(), creator(key), floor(), loans(), extra(100, creator(key)), extra(300, floor()), extra(200, loans())] {
        assert_eq!(Launch::try_from_slice(&bytes(l)).unwrap(), l);
    }
    // an unknown payee kind, a key or extra fee cut short doesn't deserialize, and a creator can't be the default key
    let mut e = Env::new();
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    let m = mint.pubkey();
    for tail in [vec![0, 0, 0, 0, 0, 0, 5], vec![0, 0, 0, 0, 0, 0, CREATOR], [&[0, 0, 0, 0, 0, 0, CREATOR][..], &key.as_ref()[..31]].concat(), vec![0, 0, 0, 0, 0, 0, FLOOR, 100], vec![0, 0, 0, 0, 0, 0, LOANS, 100]] {
        let mut ix = e.create_ix(&m, "N", "N", "", e.creation_payment(&m));
        ix.data.extend_from_slice(&tail);
        e.fails(&[ix], &[&r, &mint], "InstructionDidNotDeserialize");
    }
    let nobody = creator(Pubkey::default());
    let ix = e.launch_ix(&m, "N", "N", "", e.launch_payment(&m, &nobody), nobody);
    e.fails(&[ix], &[&r, &mint], "BadPayee");
}

#[test]
fn a_creators_key_is_signed_by_the_coins_payment() {
    let mut e = Env::new();
    let key = Pubkey::new_unique();
    let (r, mint) = (e.relayer.insecure_clone(), Keypair::new());
    let m = mint.pubkey();
    // unsigned, signed for another key, or signed w/ first buy terms
    for p in [e.creation_payment(&m), e.launch_payment(&m, &creator(Pubkey::new_unique())), e.first_buy_payment_for(&m, SOL, &recipient(1), Some(key))] {
        e.fails(&[e.launch_ix(&m, "C", "C", "", p, creator(key))], &[&r, &mint], "TermsNotSigned");
    }
    // a payment that signs a creator can't make a coin without one
    for l in [Launch::default(), holders()] {
        e.fails(&[e.launch_ix(&m, "C", "C", "", e.launch_payment(&m, &creator(key)), l)], &[&r, &mint], "BadPayment");
    }
    // first buy terms include the key
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), e.first_buy_payment(m, SOL, &recipient(1)), creator(key)), "TermsNotSigned");
    let other = |e: &Env, m: &Pubkey| e.first_buy_payment_for(m, SOL, &recipient(1), Some(Pubkey::new_unique()));
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), other(e, m), creator(key)), "TermsNotSigned");
    let keyed = |e: &Env, m: &Pubkey| e.first_buy_payment_for(m, SOL, &recipient(1), Some(key));
    e.create_buying_fails(|e, m| e.create_and_buy_ix(m, SOL, recipient(1), keyed(e, m), Launch::default()), "TermsNotSigned");
    // signed right, the first buy pays the coin's own 1.5% and the rewards part is held for the creator
    let q = math::buy(&math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::start() }, SOL).unwrap();
    let part = math::rewards_part(q.fee, REWARDS_FEE);
    let m = e.create_buying(SOL, creator(key));
    let c = e.curve();
    assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key), (REWARDS_FEE, CREATOR, key));
    assert_eq!((c.fees_owed, c.tail.rewards.held, part), (q.fee - part, part, 7 * SOL / 1_000));
    assert_eq!(deposits(&m), vec![(q.tokens_out, owner(1))]);
    let logged = events(&m);
    assert_eq!(logged[1], RewardsSet { mint: e.mint, kind: CREATOR, key }.data());
    assert_eq!(&logged[2][logged[2].len() - 8..], &part.to_le_bytes());
    e.check_books();
}

#[test]
fn a_creators_rewards_are_claimed_into_the_ring_with_its_key() {
    let key = Keypair::new();
    let mut e = Env::launched(creator(key.pubkey()));
    let got = e.buy_paying(SOL, REWARDS_FEE);
    e.sell_paying(got / 2, REWARDS_FEE);
    let (k, r) = (key.pubkey(), e.relayer.insecure_clone());
    let held = e.curve().tail.rewards.held;
    // wrong key, or the key not signing
    let other = Keypair::new();
    e.fails(&[e.claim_creator_ix(&other.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &other], "NotCreator");
    let mut ix = e.claim_creator_ix(&k, &r.pubkey(), recipient(9), 0);
    ix.accounts[2].is_signer = false;
    e.fails(&[ix], &[&r], "AccountNotSigner");
    // fee over the cap, or not below the claim
    for fee in [held, MAX_RELAY_FEE + 1] {
        e.fails(&[e.claim_creator_ix(&k, &r.pubkey(), recipient(9), fee)], &[&r, &key], "BadRelayFee");
    }
    // any relayer can send it, the fee comes out of the claim
    let by = Keypair::new();
    e.svm.airdrop(&by.pubkey(), SOL).unwrap();
    let fee = 10_000;
    let m = e.ok(&[e.claim_creator_ix(&k, &by.pubkey(), recipient(9), fee)], &[&by, &key]);
    assert_eq!(deposits(&m), vec![(held - fee, owner(9))]);
    assert_eq!(e.lamports(&by.pubkey()), SOL + fee - 2 * SIG_FEE);
    assert_eq!(events(&m), vec![CreatorClaimed { mint: e.mint, index: 0, amount: held - fee, fee, time: e.now() }.data()]);
    let c = e.curve().tail.rewards;
    assert_eq!((c.held, c.paid, c.claims), (0, held - fee, 1));
    e.out += fee;
    e.check_books();
    // nothing more to claim until there are more trades
    e.fails(&[e.claim_creator_ix(&k, &r.pubkey(), recipient(9), 0)], &[&r, &key], "NothingOwed");
    e.buy_paying(SOL, REWARDS_FEE);
    let more = e.curve().tail.rewards.held;
    let m = e.ok(&[e.claim_creator_ix(&k, &r.pubkey(), recipient(10), 0)], &[&r, &key]);
    assert_eq!(deposits(&m), vec![(more, owner(10))]);
    let c = e.curve().tail.rewards;
    assert_eq!((c.held, c.paid, c.claims), (0, held - fee + more, 2));
    e.check_books();
    // a HOLDERS coin, or one w/o rewards, has no creator to claim
    for (launch, fee_bps) in [(holders(), REWARDS_FEE), (Launch::default(), FEE)] {
        e.mint = e.create_launch("Other", "OTHER", "", launch).0;
        e.buy_paying(SOL, fee_bps);
        e.fails(&[e.claim_creator_ix(&k, &r.pubkey(), recipient(9), 0)], &[&r, &key], "NotCreator");
    }
}

#[test]
fn a_stake_takes_tokens_from_the_ring_on_a_holders_coin_only() {
    let mut e = Env::new();
    let plain = e.mint;
    let creators = e.create_launch("Creator", "CRT", "", creator(Pubkey::new_unique())).0;
    let holder = Keypair::new();
    let key = holder.pubkey();
    let head = chain(&records(20, 3))[0];
    for mint in [plain, creators] {
        e.mint = mint;
        e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
        e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "NotForHolders");
    }
    e.mint = e.create_launch("Holders", "HLD", "", holders()).0;
    e.buy_paying(SOL, REWARDS_FEE);
    // the holder's SOL has to open it: nothing sent ahead, or 1 short of rent + fee, is refused
    let (mint, fee, rent) = (e.mint, e.stake_fee, e.stake_rent());
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "Unfunded");
    e.fund_stake(&key, rent + fee - 1);
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "Unfunded");
    e.fund_stake(&key, 1);
    // the payment signs the mint, relay fee, key and the records head
    for t in [
        stake_terms(&plain, fee, &key, &head),
        stake_terms(&mint, fee + 1, &key, &head),
        stake_terms(&mint, fee, &Pubkey::new_unique(), &head),
        stake_terms(&mint, fee, &key, &[2; 32]),
        terms(SELL_TERMS, &mint, &e.tree, fee, &recipient(1), None),
    ] {
        e.keyed_fails(e.stake_as_is(e.token_payment(MIN_STAKE).signing(t), &key, head), &holder, "TermsNotSigned");
    }
    e.keyed_fails(e.stake_as_is(e.token_payment(MIN_STAKE), &key, head), &holder, "TermsNotSigned");
    // a ring transfer of 1 whole token or more, into the curve's token acct and nowhere else
    let mut p = e.token_payment(MIN_STAKE).signing(stake_terms(&mint, fee, &key, &head));
    p.data[0] = RING_DEPOSIT;
    e.keyed_fails(e.stake_as_is(p, &key, head), &holder, "BadPayment");
    e.keyed_fails(e.stake_ix(MIN_STAKE - 1, &key, head), &holder, "TooSmall");
    e.keyed_fails(e.stake_as_is(e.sol_payment(SOL).signing(stake_terms(&mint, fee, &key, &head)), &key, head), &holder, "TooSmall");
    let elsewhere = e.token_account(&Pubkey::new_unique(), &mint, 0);
    let p = e.transfer(&[Leg::Tokens(MIN_STAKE, mint, elsewhere)], &notes()).signing(stake_terms(&mint, fee, &key, &head));
    e.keyed_fails(e.stake_as_is(p, &key, head), &holder, "TokensStayInRing");
    // relay fee nonzero, capped and covered by the funding, sent by the config's relayer
    for f in [0, MAX_RELAY_FEE + 1] {
        e.stake_fee = f;
        e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "BadRelayFee");
    }
    e.stake_fee = MAX_RELAY_FEE;
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "Unfunded");
    let (r, stranger) = (e.relayer.insecure_clone(), Keypair::new());
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let mut ix = e.stake_ix(MIN_STAKE, &key, head);
    ix.accounts[9].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger, &r, &holder], "NotRelayer");
    // only its key opens it, so nobody takes a holder's stake address first
    e.stake_fee = fee;
    let mut ix = e.stake_ix(MIN_STAKE, &key, head);
    ix.accounts[4].is_signer = false;
    e.relay_fails(ix, "AccountNotSigner");
    let thief = Keypair::new();
    let theirs = stake_terms(&mint, fee, &thief.pubkey(), &head);
    let mut ix = e.stake_as_is(e.token_payment(MIN_STAKE).signing(theirs), &thief.pubkey(), head);
    ix.accounts[3].pubkey = stake_of(&mint, &key);
    e.keyed_fails(ix, &thief, "ConstraintSeeds");
    // one stake per key
    let before = e.lamports(&r.pubkey());
    e.keyed(e.stake_ix(MIN_STAKE, &key, head), &holder).unwrap();
    assert_eq!((e.lamports(&stake_of(&mint, &key)), e.lamports(&r.pubkey())), (rent, before + fee - 2 * SIG_FEE));
    e.out += fee;
    e.check_books();
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key, head), &holder, "already in use");
    e.stake_ok(MIN_STAKE, &Keypair::new(), &records(30, 3));
}

#[test]
fn a_stake_opens_and_ends_on_its_holders_sol_and_the_relayer_puts_up_none() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(SOL, REWARDS_FEE);
    let (key, r) = (Keypair::new(), e.relayer.insecure_clone());
    // every relay fee set to just the network fee (the stake's key signs too), the mock pool takes no tree fee
    e.stake_fee = 2 * SIG_FEE;
    let (rent, start) = (e.stake_rent(), e.lamports(&r.pubkey()));
    let at = stake_of(&e.mint, &key.pubkey());
    e.relay_ok(e.exit_ix(at, SIG_FEE + rent + REFILL_SOL + e.stake_fee, SIG_FEE));
    e.stakes.push(at);
    e.out += SIG_FEE;
    e.keyed(e.stake_ix(got, &key.pubkey(), chain(&records(10, 2))[0]), &key).unwrap();
    e.out += e.stake_fee;
    e.check_books();
    // ended before earning anything, the holder gets back all it opened with minus the unstake fee
    e.clock(START + HOUR / 2);
    assert_eq!(e.owed_now(&key.pubkey()), 0);
    assert_eq!(e.unstake_ok(&key, &r, 2 * SIG_FEE), rent + REFILL_SOL - 2 * SIG_FEE);
    assert_eq!(e.lamports(&r.pubkey()), start);
}

#[test]
fn stakers_share_each_hours_rewards_by_stake_and_time_in() {
    let mut e = Env::launched(holders());
    assert_eq!((e.now(), e.curve().tail.rewards.window_end), (START, START + HOUR));
    let got = e.buy_paying(30 * SOL, REWARDS_FEE);
    let (a, b, c) = (Keypair::new(), Keypair::new(), Keypair::new());
    let (ra, rb, rc) = (records(10, 3), records(20, 3), records(30, 3));
    let (tb, tc) = (got / 8, got / 8);
    let ta = 3 * tb;
    e.clock(START + 10);
    e.stake_ok(ta, &a, &ra);
    e.stake_ok(tb, &b, &rb);
    // Fees from one hour stream out over the next, split by stake among whatever is staked as it goes
    e.clock(START + 20);
    let more = e.buy_paying(10 * SOL, REWARDS_FEE);
    e.sell_paying(more / 2, REWARDS_FEE);
    let pot = e.curve().tail.rewards.pot;
    assert_eq!(pot, e.curve().tail.rewards.held);
    e.clock(START + 2 * HOUR);
    let acc0 = ((pot as u128) << 64) / (ta + tb) as u128;
    let (oa, ob) = (math::earned(0, acc0, ta), math::earned(0, acc0, tb));
    assert!(oa + ob <= pot && oa + ob + 2 >= pot && oa >= 3 * ob && oa <= 3 * ob + 2, "{oa} {ob} {pot}");
    assert_eq!(e.payout_ok(&a.pubkey(), &ra, 0, 5_000), oa - 5_000);
    assert_eq!(e.payout_ok(&b.pubkey(), &rb, 0, 5_000), ob - 5_000);
    e.check_stakes(&[a.pubkey(), b.pubkey()]);
    // a stake made mid-hour only earns from then on
    e.clock(START + 2 * HOUR + 100);
    e.buy_paying(30 * SOL, REWARDS_FEE);
    let pot = e.curve().tail.rewards.pot;
    e.clock(START + 3 * HOUR + HOUR / 2);
    e.stake_ok(tc, &c, &rc);
    let acc1 = acc0 + (((pot / 2) as u128) << 64) / (ta + tb) as u128;
    assert_eq!((e.curve().tail.rewards.acc, e.stake_account(&c.pubkey()).acc), (acc1, acc1));
    e.clock(START + 4 * HOUR);
    let acc2 = acc1 + (((pot - pot / 2) as u128) << 64) / (ta + tb + tc) as u128;
    assert_eq!(e.payout_ok(&a.pubkey(), &ra, 1, 0), math::earned(acc0, acc2, ta));
    assert_eq!(e.payout_ok(&b.pubkey(), &rb, 1, 0), math::earned(acc0, acc2, tb));
    let late = e.payout_ok(&c.pubkey(), &rc, 0, 0);
    assert_eq!(late, math::earned(acc1, acc2, tc));
    assert!((late * 10).abs_diff(pot) <= 20, "{late} {pot}");
    e.check_stakes(&[a.pubkey(), b.pubkey(), c.pubkey()]);
}

#[test]
fn a_stake_is_paid_once_an_hour_to_its_records_in_turn() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(20 * SOL, REWARDS_FEE);
    let (key, recs) = (Keypair::new(), records(50, 2));
    let k = key.pubkey();
    e.stake_ok(got / 2, &key, &recs);
    let heads = chain(&recs);
    // nothing to pay before the hour after the trades
    for t in [START, START + HOUR] {
        e.clock(t);
        e.relay_fails(e.payout_ix(&k, recs[0].clone(), heads[1], 0), "TooLittle");
    }
    e.clock(START + 2 * HOUR);
    // only the next record + the hash of the ones after it, fee up to the cap, sent by the config's relayer
    e.relay_fails(e.payout_ix(&k, recs[1].clone(), heads[2], 0), "BadRecord");
    e.relay_fails(e.payout_ix(&k, recs[0].clone(), heads[2], 0), "BadRecord");
    for r in altered(&recs[0]) {
        e.relay_fails(e.payout_ix(&k, r, heads[1], 0), "BadRecord");
    }
    e.relay_fails(e.payout_ix(&k, recs[0].clone(), heads[1], MAX_PAYOUT_FEE + 1), "BadRelayFee");
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let mut ix = e.payout_ix(&k, recs[0].clone(), heads[1], 0);
    ix.accounts[9].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger], "NotRelayer");
    let other = e.create_launch("Other", "OTHER", "", holders()).0;
    let mut ix = e.payout_ix(&k, recs[0].clone(), heads[1], 0);
    (ix.accounts[0].pubkey, ix.accounts[1].pubkey) = (curve_of(&other), vault_of(&other));
    e.relay_fails(ix, "ConstraintSeeds");
    // payout fee comes out of the payout, the stake already paid its own fee when it opened.
    let owed = e.owed_now(&k);
    assert_eq!(e.payout_ok(&k, &recs, 0, MAX_PAYOUT_FEE), owed - MAX_PAYOUT_FEE);
    // once per clock hour
    for t in [START + 2 * HOUR, START + 3 * HOUR - 1] {
        e.clock(t);
        e.relay_fails(e.payout_ix(&k, recs[1].clone(), heads[2], 0), "PaidThisHour");
    }
    e.clock(START + 3 * HOUR);
    e.relay_fails(e.payout_ix(&k, recs[1].clone(), heads[2], 0), "TooLittle");
    e.buy_paying(10 * SOL, REWARDS_FEE);
    e.clock(START + 5 * HOUR);
    e.payout_ok(&k, &recs, 1, 0);
    // past the last record nothing gets paid untill the key signs new ones
    e.buy_paying(10 * SOL, REWARDS_FEE);
    e.clock(START + 7 * HOUR);
    for (i, r) in recs.iter().enumerate() {
        e.relay_fails(e.payout_ix(&k, r.clone(), heads[i + 1], 0), "BadRecord");
    }
    let more = records(60, 2);
    let head = chain(&more)[0];
    let r = e.relayer.insecure_clone();
    let mut ix = e.refill_ix(&k, head, 0);
    ix.accounts[1].is_signer = false;
    e.fails(&[ix], &[&r], "AccountNotSigner");
    let not_it = Keypair::new();
    let mut ix = e.refill_ix(&k, head, 0);
    ix.accounts[1].pubkey = not_it.pubkey();
    e.fails(&[ix], &[&r, &not_it], "ConstraintSeeds");
    e.fails(&[e.refill_ix(&k, head, MAX_PAYOUT_FEE + 1)], &[&r, &key], "BadRelayFee");
    let mut ix = e.refill_ix(&k, head, 0);
    ix.accounts[3].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger, &key], "NotRelayer");
    e.refill_ok(&key, &more, 7_000);
    // next payout puts the refill fee back into what the stake keeps
    let owed = e.owed_now(&k);
    assert_eq!(e.payout_ok(&k, &more, 0, 3_000), owed - 10_000);
    e.check_stakes(&[k]);
}

#[test]
fn a_stake_ends_when_its_key_signs_and_any_relayer_sends_it() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(20 * SOL, REWARDS_FEE);
    let (a, b) = (Keypair::new(), Keypair::new());
    e.stake_ok(got / 4, &a, &records(10, 2));
    e.stake_ok(got / 4, &b, &records(20, 2));
    e.buy_paying(10 * SOL, REWARDS_FEE);
    e.clock(START + HOUR + HOUR / 2);
    let (r, by) = (e.relayer.insecure_clone(), Keypair::new());
    e.svm.airdrop(&by.pubkey(), SOL).unwrap();
    // the key has to sign, and only for its own stake
    let mut ix = e.unstake_ix(&a.pubkey(), &by.pubkey(), 0);
    ix.accounts[5].is_signer = false;
    e.fails(&[ix], &[&by], "AccountNotSigner");
    let mut ix = e.unstake_ix(&a.pubkey(), &by.pubkey(), 0);
    ix.accounts[5].pubkey = b.pubkey();
    e.fails(&[ix], &[&by, &b], "ConstraintSeeds");
    // what it owes goes to the config's relayer, nobody else
    let mut ix = e.unstake_ix(&a.pubkey(), &by.pubkey(), 0);
    ix.accounts[14].pubkey = by.pubkey();
    e.fails(&[ix], &[&by, &a], "NotRelayer");
    // fee up to the cap, the holder gets its earnings back along with its SOL
    e.fails(&[e.unstake_ix(&a.pubkey(), &by.pubkey(), MAX_PAYOUT_FEE + 1)], &[&by, &a], "BadRelayFee");
    let owed = e.owed_now(&a.pubkey());
    assert_eq!(e.unstake_ok(&a, &by, MAX_PAYOUT_FEE), owed + e.stake_rent() + REFILL_SOL - MAX_PAYOUT_FEE);
    e.check_stakes(&[b.pubkey()]);
    // b gets the rest of the hour to itself, then the config's relayer ends it
    let half = e.owed_now(&b.pubkey());
    e.clock(START + 2 * HOUR);
    assert!(e.owed_now(&b.pubkey()) > 2 * half);
    e.unstake_ok(&b, &r, 0);
    let c = e.curve().tail.rewards;
    assert_eq!((c.staked, c.stakes), (0, 0));
    e.check_stakes(&[]);
}

#[test]
fn a_stake_pays_its_refills_at_once_and_its_payouts_fill_it_up_again() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(30 * SOL, REWARDS_FEE);
    let (key, r) = (Keypair::new(), e.relayer.insecure_clone());
    let k = key.pubkey();
    e.stake_ok(got, &key, &records(10, 2));
    // No payout here: five max-fee refills use up all it keeps, and the relayer is paid on the spot each time
    let start = e.lamports(&r.pubkey());
    for i in 1..=5 {
        e.refill_ok(&key, &records(20 + i as u8, 2), MAX_PAYOUT_FEE);
        assert_eq!((e.stake_spare(&k), e.stake_account(&k).fee_due), (REFILL_SOL - i * MAX_PAYOUT_FEE, 0));
    }
    assert_eq!(e.lamports(&r.pubkey()), start + REFILL_SOL - 10 * SIG_FEE);
    // one more on credit, then none until a payout
    let recs = records(30, 9);
    let heads = chain(&recs);
    e.refill_ok(&key, &recs, MAX_PAYOUT_FEE);
    assert_eq!((e.stake_spare(&k), e.stake_account(&k).fee_due), (0, MAX_PAYOUT_FEE));
    for fee in [1, MAX_PAYOUT_FEE] {
        e.fails(&[e.refill_ix(&k, chain(&records(60, 2))[0], fee)], &[&r, &key], "EarnFirst");
    }
    assert_eq!(e.stake_account(&k).head, heads[0]);
    // first payout also clears what it owes, each one puts a refill's worth back until it's at what it opened with
    let mut t = START + 2 * HOUR;
    for i in 0..6u64 {
        e.clock(t);
        let owed = e.owed_now(&k);
        let due = if i == 0 { MAX_PAYOUT_FEE } else { 0 };
        let kept = if i < 5 { MAX_PAYOUT_FEE } else { 0 };
        assert_eq!(e.payout_ok(&k, &recs, i as usize, 5_000), owed - 5_000 - due - kept);
        assert_eq!((e.stake_spare(&k), e.stake_account(&k).fee_due), ((5 * MAX_PAYOUT_FEE).min((i + 1) * MAX_PAYOUT_FEE), 0));
        e.buy_paying(10 * SOL, REWARDS_FEE);
        t += 2 * HOUR;
    }
    // and it all goes back to the holder
    e.clock(t);
    let owed = e.owed_now(&k);
    assert_eq!(e.unstake_ok(&key, &r, 5_000), owed + e.stake_rent() + REFILL_SOL - 5_000);
}

#[test]
fn a_stake_opened_on_its_rent_alone_owes_one_refill_at_most() {
    let mut e = Env::launched(holders());
    e.stake_keeps = 0;
    let got = e.buy_paying(30 * SOL, REWARDS_FEE);
    let (a, b, r) = (Keypair::new(), Keypair::new(), e.relayer.insecure_clone());
    let recs = records(10, 4);
    for k in [&a, &b] {
        e.stake_ok(got / 4, k, &recs);
    }
    e.refill_ok(&a, &recs, 15_000);
    e.fails(&[e.refill_ix(&a.pubkey(), chain(&recs)[1], 5_001)], &[&r, &a], "EarnFirst");
    e.refill_ok(&a, &recs, 5_000);
    e.refill_ok(&a, &recs, 0);
    assert_eq!(e.stake_account(&a.pubkey()).fee_due, MAX_PAYOUT_FEE);
    // SOL sent to its address later counts too, what it holds gets used first
    e.fund_stake(&a.pubkey(), 3_000);
    e.fails(&[e.refill_ix(&a.pubkey(), chain(&recs)[1], 3_001)], &[&r, &a], "EarnFirst");
    e.refill_ok(&a, &recs, 3_000);
    // next payout pays off what it owes and starts filling it back up
    e.clock(START + 2 * HOUR);
    let owed = e.owed_now(&a.pubkey());
    assert_eq!(e.payout_ok(&a.pubkey(), &recs, 0, 5_000), owed - 5_000 - 2 * MAX_PAYOUT_FEE);
    assert_eq!((e.stake_spare(&a.pubkey()), e.stake_account(&a.pubkey()).fee_due), (MAX_PAYOUT_FEE, 0));
    e.refill_ok(&a, &recs, MAX_PAYOUT_FEE);
    assert_eq!(e.stake_account(&a.pubkey()).fee_due, 0);

    // a legacy stake owing more than the limit gets no refill either, and is paid like any other
    let owe = |e: &mut Env, fee_due: u64| {
        let at = stake_of(&e.mint, &b.pubkey());
        let mut acc = e.svm.get_account(&at).unwrap();
        let mut data = vec![];
        Stake { fee_due, ..e.stake_account(&b.pubkey()) }.try_serialize(&mut data).unwrap();
        acc.data = data;
        e.svm.set_account(at, acc).unwrap();
    };
    owe(&mut e, 3 * MAX_PAYOUT_FEE);
    e.fails(&[e.refill_ix(&b.pubkey(), chain(&recs)[1], 1)], &[&r, &b], "EarnFirst");
    // if only a little is left after costs, the payout keeps half of it at most
    let owed = e.owed_now(&b.pubkey());
    owe(&mut e, owed - 5_000 - 101);
    assert_eq!(e.payout_ok(&b.pubkey(), &recs, 0, 5_000), 51);
    assert_eq!((e.stake_spare(&b.pubkey()), e.stake_account(&b.pubkey()).fee_due), (50, 0));
    e.check_stakes(&[a.pubkey(), b.pubkey()]);
}

#[test]
fn a_payout_covers_its_costs_and_an_ending_stake_pays_what_it_owes_from_its_sol() {
    let mut e = Env::launched(holders());
    // 0.7% of 0.002 SOL, same on every build: too little for a payout
    let got = e.buy_paying(2_000_000, REWARDS_FEE);
    let (key, recs) = (Keypair::new(), records(10, 2));
    let k = key.pubkey();
    // funded with rent only, nothing kept for refills
    e.stake_keeps = 0;
    e.stake_ok(got, &key, &recs);
    e.clock(START + 2 * HOUR);
    let owed = e.owed_now(&k);
    assert!(owed < 2 * MAX_PAYOUT_FEE && owed + 1 >= 14_000, "{owed}");
    e.relay_fails(e.payout_ix(&k, recs[0].clone(), chain(&recs)[1], 0), "TooLittle");
    // the refill fee waits for a payout. ending first, the stake pays it + the unstake fee from earnings and its SOL
    let r = e.relayer.insecure_clone();
    e.refill_ok(&key, &records(20, 2), MAX_PAYOUT_FEE);
    assert_eq!(e.stake_account(&k).fee_due, MAX_PAYOUT_FEE);
    assert_eq!(e.unstake_ok(&key, &r, MAX_PAYOUT_FEE), owed + e.stake_rent() - 2 * MAX_PAYOUT_FEE);
}

#[test]
fn rewards_wait_while_nobody_stakes() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(20 * SOL, REWARDS_FEE);
    let pot = e.curve().tail.rewards.pot;
    // hours go by with nothing staked. a stake made then gets all of it over the hour after the one it's made in
    e.clock(START + 5 * HOUR + 100);
    let (key, recs) = (Keypair::new(), records(10, 2));
    e.stake_ok(got, &key, &recs);
    let c = e.curve().tail.rewards;
    assert_eq!((c.pot, c.stream, c.window_end), (pot, 0, START + 6 * HOUR));
    e.clock(START + 7 * HOUR);
    let owed = e.owed_now(&key.pubkey());
    assert!(owed <= pot && owed + 1 >= pot, "{owed} {pot}");
    e.payout_ok(&key.pubkey(), &recs, 0, 0);
    // a stream nobody is left to take goes back into the pot for the next stake
    e.buy_paying(10 * SOL, REWARDS_FEE);
    let pot = e.curve().tail.rewards.pot;
    e.clock(START + 8 * HOUR + HOUR / 2);
    let r = e.relayer.insecure_clone();
    let half = e.owed_now(&key.pubkey());
    assert!(half <= pot / 2 && half + 1 >= pot / 2, "{half} {pot}");
    e.unstake_ok(&key, &r, 0);
    let (next, recs) = (Keypair::new(), records(20, 2));
    e.clock(START + 9 * HOUR + 10);
    e.stake_ok(got, &next, &recs);
    assert_eq!(e.curve().tail.rewards.pot, pot - pot / 2);
    e.clock(START + 11 * HOUR);
    let owed = e.owed_now(&next.pubkey());
    assert!(owed <= pot - pot / 2 && owed + 1 >= pot - pot / 2, "{owed} {pot}");
    e.payout_ok(&next.pubkey(), &recs, 0, 0);
    e.check_stakes(&[next.pubkey()]);
}

#[test]
fn stakes_trades_and_payouts_in_any_order_keep_the_books() {
    let mut e = Env::launched(holders());
    let r = e.relayer.insecure_clone();
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut rand = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    // (key, payout records, index of the next one)
    let mut stakes: Vec<(Keypair, Vec<RingRecipient>, usize)> = vec![];
    let mut settles = 0;
    let (mut payouts, mut refused) = (0, 0);
    e.buy_paying(30 * SOL, REWARDS_FEE);
    for step in 0..200u64 {
        e.clock(e.now() + rand(2_400) as i64);
        let free = e.ring_tokens();
        match rand(6) {
            0 | 1 => {
                e.buy_paying(SOL + rand(8 * SOL), REWARDS_FEE);
            }
            2 => {
                if math::sell(&e.curve().reserves(), free / 3).is_ok() {
                    e.sell_paying(free / 3, REWARDS_FEE);
                }
            }
            3 if free >= MIN_STAKE => {
                let (key, recs) = (Keypair::new(), records(10 + (step % 100) as u8, 3));
                e.stake_fee = 1 + rand(MAX_RELAY_FEE / 10);
                e.stake_keeps = if rand(3) == 0 { rand(REFILL_SOL) } else { REFILL_SOL };
                e.stake_ok(MIN_STAKE + rand(free - MIN_STAKE + 1), &key, &recs);
                stakes.push((key, recs, 0));
            }
            4 if !stakes.is_empty() => {
                let i = rand(stakes.len() as u64) as usize;
                let k = stakes[i].0.pubkey();
                if stakes[i].2 == stakes[i].1.len() {
                    let recs = records(150 + (step % 100) as u8, 3);
                    e.refill_ok(&stakes[i].0, &recs, rand(MAX_PAYOUT_FEE + 1));
                    (stakes[i].1, stakes[i].2) = (recs, 0);
                } else {
                    let (fee, s, owed) = (rand(MAX_PAYOUT_FEE + 1), e.stake_account(&k), e.owed_now(&k));
                    let (recs, n) = (&stakes[i].1, stakes[i].2);
                    if s.paid_window >= math::window_end(e.now()) {
                        e.relay_fails(e.payout_ix(&k, recs[n].clone(), chain(recs)[n + 1], fee), "PaidThisHour");
                        refused += 1;
                    } else if owed < PAYOUT_MIN || owed <= fee + s.fee_due {
                        e.relay_fails(e.payout_ix(&k, recs[n].clone(), chain(recs)[n + 1], fee), "TooLittle");
                        refused += 1;
                    } else {
                        e.payout_ok(&k, recs, n, fee);
                        stakes[i].2 += 1;
                        (settles, payouts) = (settles + 1, payouts + 1);
                    }
                }
            }
            5 if !stakes.is_empty() => {
                let (key, _, _) = stakes.remove(rand(stakes.len() as u64) as usize);
                let fee = rand(MAX_PAYOUT_FEE + 1);
                let by = if rand(2) == 0 {
                    r.insecure_clone()
                } else {
                    let by = Keypair::new();
                    e.svm.airdrop(&by.pubkey(), SOL).unwrap();
                    by
                };
                e.unstake_ok(&key, &by, fee);
                settles += 1;
            }
            _ => {}
        }
        let keys: Vec<Pubkey> = stakes.iter().map(|s| s.0.pubkey()).collect();
        e.check_stakes(&keys);
    }
    assert!(payouts > 10 && refused > 0, "{payouts} {refused}");
    // Everyone unstakes: held = pot + the unstreamed rest, plus at most a lamport of dust per settlement
    for (key, _, _) in std::mem::take(&mut stakes) {
        e.unstake_ok(&key, &r, 0);
        settles += 1;
    }
    e.buy_paying(5 * SOL, REWARDS_FEE);
    let (s, held) = (e.stream(), e.curve().tail.rewards.held);
    let left = s.pot + (s.stream - s.streamed);
    assert!(left <= held && held - left <= settles, "{held} {left} {settles}");
    // and the next stake gets all of it within 2 hours
    let (key, recs) = (Keypair::new(), records(1, 2));
    e.stake_ok(e.ring_tokens(), &key, &recs);
    e.clock(e.now() + 2 * HOUR);
    let owed = e.owed_now(&key.pubkey());
    assert!(owed <= left && owed + 2 >= left, "{owed} {left}");
    e.payout_ok(&key.pubkey(), &recs, 0, 0);
    assert!(e.curve().tail.rewards.held <= settles + 2);
}

#[cfg(feature = "devnet")]
#[test]
fn a_coin_with_stakes_open_doesnt_close() {
    let mut e = Env::launched(holders());
    let got = e.buy_paying(10 * SOL, REWARDS_FEE);
    let key = Keypair::new();
    e.stake_ok(got, &key, &records(10, 2));
    let (a, r, mint, to) = (e.authority.insecure_clone(), e.relayer.insecure_clone(), e.mint, Pubkey::new_unique());
    e.fails(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a], "StakesOpen");
    e.unstake_ok(&key, &r, 0);
    e.ok(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a]);
}

#[test]
fn rewards_compute_units_leave_room_for_the_pool() {
    let mut e = Env::launched(holders());
    let r = e.relayer.insecure_clone();
    let got = e.buy_paying(20 * SOL, REWARDS_FEE);
    let (key, recs) = (Keypair::new_from_array([0x70; 32]), records(70, 2));
    let heads = chain(&recs);
    e.fund_stake(&key.pubkey(), e.stake_rent() + REFILL_SOL + e.stake_fee);
    let stake = e.keyed(e.stake_ix(got / 2, &key.pubkey(), heads[0]), &key).unwrap().compute_units_consumed;
    let buy = e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None)).compute_units_consumed;
    e.clock(START + 2 * HOUR + 10);
    let streaming = e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None)).compute_units_consumed;
    let refill = e.ok(&[e.refill_ix(&key.pubkey(), heads[0], 10_000)], &[&r, &key]).compute_units_consumed;
    // includes the stake's top-up
    let payout = e.relay_ok(e.payout_ix(&key.pubkey(), recs[0].clone(), heads[1], 5_000)).compute_units_consumed;
    e.clock(START + 4 * HOUR);
    let unstake = e.ok(&[e.unstake_ix(&key.pubkey(), &r.pubkey(), 0)], &[&r, &key]).compute_units_consumed;
    let creator_key = Keypair::new();
    e.mint = e.create_launch("Creator", "CRT", "", creator(creator_key.pubkey())).0;
    e.relay_ok(e.buy_ix(SOL, 0, recipient(1), None));
    let claim = e.ok(&[e.claim_creator_ix(&creator_key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &creator_key]).compute_units_consumed;
    println!("compute units with the mock pool: stake {stake}, buy {buy}, buy opening an hour {streaming}, payout {payout}, refill {refill}, unstake {unstake}, creator claim {claim}");
    assert!(stake < 70_000 && buy < 70_000 && streaming < 70_000 && payout < 50_000 && refill < 15_000 && unstake < 75_000 && claim < 35_000);
}

// floor

#[test]
fn a_floor_coins_part_stays_in_it_and_tokens_hand_in_against_it_on_the_curve_and_in_the_pool() {
    let mut e = Env::new();
    let (mint, m) = e.create_launch("Floor", "FLR", "", floor());
    e.mint = mint;
    let c = e.curve();
    assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key), (REWARDS_FEE, FLOOR, Pubkey::default()));
    assert_eq!(e.svm.get_account(&curve_of(&mint)).unwrap().data.len(), 244);
    assert_eq!(events(&m)[1], RewardsSet { mint, kind: FLOOR, key: Pubkey::default() }.data());
    // 0.7% of the trade is the floor
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    assert_eq!(e.curve().tail.rewards.held, 28 * SOL / 100);
    let mut last = (e.curve().tail.rewards.held, e.mint_account().supply);
    // a quarter handed back on the curve gets 98% of its share of that, minus the relay fee
    e.relay_fee = 10_000;
    let share = (28 * SOL / 100) as u128 * (got / 4) as u128 / math::TOTAL_SUPPLY as u128;
    let out = e.hand_in_ok(got / 4);
    assert!(((out + 10_000) as u128).abs_diff(share * 98 / 100) <= 1, "{out} {share}");
    floor_held_up(&e, &mut last);
    // a sale still goes to the curve at its price and feeds the floor
    e.relay_fee = 0;
    e.sell_paying(got / 4, REWARDS_FEE);
    floor_held_up(&e, &mut last);
    e.buy_paying(150 * SOL, REWARDS_FEE);
    assert!(e.curve().bonded);
    floor_held_up(&e, &mut last);
    // boosts burn, so the same floor sits under fewer tokens, and hand ins go on in the pool
    let who = e.relayer.insecure_clone();
    e.boost_ok(&who, 100);
    floor_held_up(&e, &mut last);
    e.hand_in_ok(got / 4);
    floor_held_up(&e, &mut last);
    e.boost_ok(&who, 300);
    floor_held_up(&e, &mut last);
    let more = e.buy_paying(SOL, REWARDS_FEE);
    e.sell_paying(more / 2, REWARDS_FEE);
    floor_held_up(&e, &mut last);
    // the platform's claim leaves the floor alone
    let (a, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
    e.svm.airdrop(&to, 1_000_000_000).unwrap();
    let (owed, held) = (e.curve().fees_owed, e.curve().tail.rewards.held);
    e.ok(&[e.claim_ix(&a.pubkey(), &to)], &[&a]);
    assert_eq!((e.lamports(&to), e.curve().tail.rewards.held), (1_000_000_000 + owed, held));
    e.out += owed;
    e.check_books();
    assert_eq!(e.curve().tail.rewards.claims, 2);
}

#[test]
fn a_hand_in_pays_out_only_as_its_payment_signs_and_only_on_a_floor_coin() {
    let mut e = Env::new();
    let plain = e.mint;
    let others = [plain, e.create_launch("Holders", "HLD", "", holders()).0, e.create_launch("Creator", "CRT", "", creator(Pubkey::new_unique())).0];
    for mint in others {
        e.mint = mint;
        let fee = e.curve().fee_bps;
        let got = e.buy_paying(10 * SOL, fee);
        e.relay_fails(e.hand_in_ix(got / 2, 0, recipient(5)), "NoFloor");
    }
    e.mint = e.create_launch("Floor", "FLR", "", floor()).0;
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    let (mint, tree, part) = (e.mint, e.tree, got / 4);
    // unsigned, or signed as a sale, for another coin, another relay fee or recipient, or with a refund
    e.relay_fails(e.hand_in_as_is(e.token_payment(part), 0, recipient(5)), "TermsNotSigned");
    for t in [
        terms(SELL_TERMS, &mint, &tree, 0, &recipient(5), None),
        terms(HAND_IN_TERMS, &plain, &tree, 0, &recipient(5), None),
        terms(HAND_IN_TERMS, &mint, &tree, 1, &recipient(5), None),
        terms(HAND_IN_TERMS, &mint, &tree, 0, &recipient(6), None),
        terms(HAND_IN_TERMS, &mint, &tree, 0, &recipient(5), Some(&recipient(6))),
    ] {
        e.relay_fails(e.hand_in_as_is(e.token_payment(part).signing(t), 0, recipient(5)), "TermsNotSigned");
    }
    let signed = terms(HAND_IN_TERMS, &mint, &tree, 0, &recipient(5), None);
    for to in altered(&recipient(5)) {
        e.relay_fails(e.hand_in_as_is(e.token_payment(part).signing(signed), 0, to), "TermsNotSigned");
    }
    // tokens out of the ring into the curve's token acct, nothing else
    let mut p = e.token_payment(part).signing(signed);
    p.data[0] = RING_DEPOSIT;
    e.relay_fails(e.hand_in_as_is(p, 0, recipient(5)), "BadPayment");
    e.relay_fails(e.hand_in_with(e.sol_payment(SOL), 0, recipient(5)), "BadPayment");
    let elsewhere = e.token_account(&Pubkey::new_unique(), &mint, 0);
    e.relay_fails(e.hand_in_with(e.transfer(&[Leg::Tokens(part, mint, elsewhere)], &notes()), 0, recipient(5)), "TokensStayInRing");
    e.relay_fails(e.hand_in_with(e.transfer(&[Leg::Tokens(part, mint, token_vault_of(&mint))], &leaving()), 0, recipient(5)), "NoteOutsideRing");
    // dust, a relay fee over the cap or not below the payout, slippage
    e.relay_fails(e.hand_in_ix(1, 0, recipient(5)), "TooSmall");
    let sol = math::hand_in(e.curve().tail.rewards.held, e.mint_account().supply, part).unwrap();
    for fee in [sol, MAX_RELAY_FEE + 1] {
        e.relay_fee = fee;
        e.relay_fails(e.hand_in_ix(part, 0, recipient(5)), "BadRelayFee");
    }
    e.relay_fee = 0;
    e.relay_fails(e.hand_in_ix(part, sol + 1, recipient(5)), "Slippage");
    // only the config's relayer sends it, and the mint goes in writable for the burn
    let (r, stranger) = (e.relayer.insecure_clone(), Keypair::new());
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let mut ix = e.hand_in_ix(part, 0, recipient(5));
    ix.accounts[12].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger, &r], "NotRelayer");
    let mut ix = e.hand_in_ix(part, 0, recipient(5));
    ix.accounts[1].is_writable = false;
    e.relay_fails(ix, "ConstraintMut");
    // none of that moved anything, signed right it goes through
    e.check_books();
    e.hand_in_ok(part);
}

#[test]
fn the_floor_per_token_only_goes_up_and_every_holder_can_hand_everything_in() {
    let mut e = Env::launched(floor());
    let who = e.relayer.insecure_clone();
    let mut last = (0, math::TOTAL_SUPPLY);
    let (mut held, mut hand_ins) = (vec![], 0);
    for (i, sol) in [3, 25, 1, 9, 14, 2].into_iter().enumerate() {
        held.push(e.buy_paying(sol * SOL, REWARDS_FEE));
        floor_held_up(&e, &mut last);
        if i % 2 == 1 {
            let part = held[i - 1] / 3;
            e.hand_in_ok(part);
            held[i - 1] -= part;
            hand_ins += 1;
            floor_held_up(&e, &mut last);
        }
    }
    let part = held[1] / 2;
    e.sell_paying(part, REWARDS_FEE);
    held[1] -= part;
    held.push(e.buy_paying(150 * SOL, REWARDS_FEE));
    assert!(e.curve().bonded);
    for t in [30, 120, 300] {
        e.boost_ok(&who, t);
        floor_held_up(&e, &mut last);
    }
    held.push(e.buy_paying(5 * SOL, REWARDS_FEE));
    assert_eq!(held.iter().sum::<u64>(), e.ring_tokens());
    // everyone hands all of it in, two goes each, whatever pays less than the relay fee stays put
    e.relay_fee = 10_000;
    let mut kept = 0;
    for h in held {
        for part in [h / 2, h - h / 2] {
            match math::hand_in(e.curve().tail.rewards.held, e.mint_account().supply, part) {
                Ok(sol) if sol > e.relay_fee => {
                    e.hand_in_ok(part);
                    hand_ins += 1;
                }
                _ => kept += part,
            }
            floor_held_up(&e, &mut last);
        }
    }
    // the floor still holds the pool's share
    assert_eq!(e.ring_tokens(), kept);
    let c = e.curve();
    assert!(c.tail.rewards.held > 0);
    assert_eq!(c.tail.rewards.claims, hand_ins);
}

#[test]
fn a_floor_coin_takes_no_stakes_has_no_creator_and_its_first_buy_feeds_the_floor() {
    let mut e = Env::new();
    let q = math::buy(&math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::start() }, SOL).unwrap();
    let part = math::rewards_part(q.fee, REWARDS_FEE);
    e.create_buying(SOL, floor());
    let c = e.curve();
    assert_eq!((c.tail.rewards.kind, c.fees_owed, c.tail.rewards.held), (FLOOR, q.fee - part, part));
    e.check_books();
    let (key, r) = (Keypair::new(), e.relayer.insecure_clone());
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key.pubkey(), chain(&records(20, 2))[0]), &key, "NotForHolders");
    e.fails(&[e.claim_creator_ix(&key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &key], "NotCreator");
}

#[test]
fn floor_compute_units_leave_room_for_the_pool() {
    let mut e = Env::launched(floor());
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    e.relay_fee = 10_000;
    let curve = e.relay_ok(e.hand_in_ix(got / 4, 0, recipient(5))).compute_units_consumed;
    e.relay_ok(e.buy_ix(200 * SOL, 0, recipient(3), Some(recipient(4))));
    assert!(e.curve().bonded);
    let pool = e.relay_ok(e.hand_in_ix(got / 4, 0, recipient(5))).compute_units_consumed;
    println!("compute units with the mock pool: hand in {curve}, in the pool {pool}");
    assert!(curve < 70_000 && pool < 70_000);
}

// loans

#[test]
fn a_loans_coins_part_is_its_pot_and_tokens_borrow_against_it_on_the_curve_and_in_the_pool() {
    let mut e = Env::new();
    let (mint, m) = e.create_launch("Loans", "LEND", "", loans());
    e.mint = mint;
    let c = e.curve();
    assert_eq!((c.fee_bps, c.tail.rewards.kind, c.tail.rewards.key), (REWARDS_FEE, LOANS, Pubkey::default()));
    assert_eq!(e.svm.get_account(&curve_of(&mint)).unwrap().data.len(), 244);
    assert_eq!(events(&m)[1], RewardsSet { mint, kind: LOANS, key: Pubkey::default() }.data());
    // 0.7% of the trade is the pot
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    assert_eq!(e.curve().tail.rewards.held, 28 * SOL / 100);
    let mut last = (28 * SOL / 100, math::TOTAL_SUPPLY);
    // a quarter locked on the curve borrows 98% of its share, the relay fee comes out of the loan's own SOL
    let share = (28 * SOL / 100) as u128 * (got / 4) as u128 / math::TOTAL_SUPPLY as u128;
    let (a, b, c) = (Keypair::new(), Keypair::new(), Keypair::new());
    let lent = e.borrow_ok(got / 4, &a);
    assert!((lent as u128).abs_diff(share * 98 / 100) <= 1, "{lent} {share}");
    lending_held_up(&e, &mut last);
    // the next quarter gets the same, whats lent out still counts
    assert!(e.borrow_ok(got / 4, &b).abs_diff(lent) <= 1);
    lending_held_up(&e, &mut last);
    // trades go on at the curve's price and feed the pot, the locked tokens sit apart from the reserve
    e.sell_paying(got / 4, REWARDS_FEE);
    lending_held_up(&e, &mut last);
    e.buy_paying(150 * SOL, REWARDS_FEE);
    assert!(e.curve().bonded);
    let who = e.relayer.insecure_clone();
    e.boost_ok(&who, 100);
    lending_held_up(&e, &mut last);
    // paid back in the pool, the same tokens then borrow more: the pot grew and the boost burned
    assert_eq!(e.repay_ok(&a, 10_000), lent);
    lending_held_up(&e, &mut last);
    assert!(e.borrow_ok(got / 4, &c) > lent);
    e.boost_ok(&who, 300);
    lending_held_up(&e, &mut last);
    // the platform's claim leaves the pot alone
    let (auth, to) = (e.authority.insecure_clone(), Pubkey::new_unique());
    e.svm.airdrop(&to, 1_000_000_000).unwrap();
    let (owed, held) = (e.curve().fees_owed, e.curve().tail.rewards.held);
    e.ok(&[e.claim_ix(&auth.pubkey(), &to)], &[&auth]);
    assert_eq!((e.lamports(&to), e.curve().tail.rewards.held), (1_000_000_000 + owed, held));
    e.out += owed;
    e.check_books();
    let r = e.curve().tail.rewards;
    assert_eq!((r.stakes, r.claims), (2, 3));
}

#[test]
fn a_loan_goes_out_only_as_its_payment_signs_and_only_on_a_loans_coin() {
    let mut e = Env::new();
    let (plain, lender) = (e.mint, Keypair::new());
    let key = lender.pubkey();
    let others = [plain, e.create_launch("Holders", "HLD", "", holders()).0, e.create_launch("Creator", "CRT", "", creator(Pubkey::new_unique())).0, e.create_launch("Floor", "FLR", "", floor()).0];
    for mint in others {
        e.mint = mint;
        let fee = e.curve().fee_bps;
        let got = e.buy_paying(10 * SOL, fee);
        e.keyed_fails(e.borrow_ix(got / 2, &key, 0), &lender, "NoLoans");
    }
    e.mint = e.create_launch("Loans", "LEND", "", loans()).0;
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    let (mint, tree, part, fee, rent) = (e.mint, e.tree, got / 4, e.stake_fee, e.loan_rent());
    // the holder's SOL opens it: nothing sent ahead, or 1 short of rent + fee, is refused
    e.keyed_fails(e.borrow_ix(part, &key, 0), &lender, "Unfunded");
    e.fund_loan(&key, rent + fee - 1);
    e.keyed_fails(e.borrow_ix(part, &key, 0), &lender, "Unfunded");
    e.fund_loan(&key, 1);
    // unsigned, or signed as a sale or a hand in, for another coin, tree, relay fee, recipient or key
    e.keyed_fails(e.borrow_as_is(e.token_payment(part), &key, 0, recipient(6)), &lender, "TermsNotSigned");
    for t in [
        terms(SELL_TERMS, &mint, &tree, fee, &recipient(6), None),
        terms(HAND_IN_TERMS, &mint, &tree, fee, &recipient(6), None),
        borrow_terms(&plain, &tree, fee, &recipient(6), &key),
        borrow_terms(&mint, &Pubkey::new_unique(), fee, &recipient(6), &key),
        borrow_terms(&mint, &tree, fee + 1, &recipient(6), &key),
        borrow_terms(&mint, &tree, fee, &recipient(7), &key),
        borrow_terms(&mint, &tree, fee, &recipient(6), &Pubkey::new_unique()),
    ] {
        e.keyed_fails(e.borrow_as_is(e.token_payment(part).signing(t), &key, 0, recipient(6)), &lender, "TermsNotSigned");
    }
    let signed = borrow_terms(&mint, &tree, fee, &recipient(6), &key);
    for to in altered(&recipient(6)) {
        e.keyed_fails(e.borrow_as_is(e.token_payment(part).signing(signed), &key, 0, to), &lender, "TermsNotSigned");
    }
    // tokens out of the ring into the curve's token acct, nothing else
    let mut p = e.token_payment(part).signing(signed);
    p.data[0] = RING_DEPOSIT;
    e.keyed_fails(e.borrow_as_is(p, &key, 0, recipient(6)), &lender, "BadPayment");
    e.keyed_fails(e.borrow_as_is(e.sol_payment(SOL).signing(signed), &key, 0, recipient(6)), &lender, "BadPayment");
    let elsewhere = e.token_account(&Pubkey::new_unique(), &mint, 0);
    e.keyed_fails(e.borrow_as_is(e.transfer(&[Leg::Tokens(part, mint, elsewhere)], &notes()).signing(signed), &key, 0, recipient(6)), &lender, "TokensStayInRing");
    e.keyed_fails(e.borrow_as_is(e.transfer(&[Leg::Tokens(part, mint, token_vault_of(&mint))], &leaving()).signing(signed), &key, 0, recipient(6)), &lender, "NoteOutsideRing");
    // dust, slippage, a relay fee of 0 or over the cap, a relayer the config doesnt trust
    e.keyed_fails(e.borrow_ix(1, &key, 0), &lender, "TooSmall");
    let r = e.curve().tail.rewards;
    let sol = math::loan(r.held, r.paid, e.mint_account().supply, part).unwrap();
    e.keyed_fails(e.borrow_ix(part, &key, sol + 1), &lender, "Slippage");
    for f in [0, MAX_RELAY_FEE + 1] {
        e.stake_fee = f;
        e.keyed_fails(e.borrow_ix(part, &key, 0), &lender, "BadRelayFee");
    }
    e.stake_fee = fee;
    let (r, stranger) = (e.relayer.insecure_clone(), Keypair::new());
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let mut ix = e.borrow_ix(part, &key, 0);
    ix.accounts[13].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger, &r, &lender], "NotRelayer");
    // only its key opens it, so nobody else takes the SOL sent ahead for it
    let mut ix = e.borrow_ix(part, &key, 0);
    ix.accounts[5].is_signer = false;
    e.relay_fails(ix, "AccountNotSigner");
    let thief = Keypair::new();
    let theirs = borrow_terms(&mint, &tree, fee, &recipient(6), &thief.pubkey());
    let mut ix = e.borrow_as_is(e.token_payment(part).signing(theirs), &thief.pubkey(), 0, recipient(6));
    ix.accounts[4].pubkey = loan_of(&mint, &key);
    e.keyed_fails(ix, &thief, "ConstraintSeeds");
    // none of that moved anything, signed right it goes through, one loan per key
    e.check_books();
    let before = e.lamports(&r.pubkey());
    e.keyed(e.borrow_ix(part, &key, sol), &lender).unwrap();
    assert_eq!((e.lamports(&loan_of(&mint, &key)), e.lamports(&r.pubkey())), (rent, before + fee - 2 * SIG_FEE));
    e.out += fee;
    e.check_books();
    e.keyed_fails(e.borrow_ix(part, &key, 0), &lender, "already in use");
    e.borrow_ok(part, &Keypair::new());
}

#[test]
fn a_loan_opened_on_more_sol_than_it_needs_gives_all_of_it_back_but_the_fees() {
    let mut e = Env::launched(loans());
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    let (key, more) = (Keypair::new(), 3_000_000);
    e.fund_loan(&key.pubkey(), more);
    let lent = e.borrow_ok(got / 4, &key);
    assert_eq!(e.lamports(&loan_of(&e.mint, &key.pubkey())), e.loan_rent() + more);
    assert_eq!(e.repay_ok(&key, 10_000), lent);
}

#[test]
fn a_loan_ends_only_when_its_key_signs_and_exactly_what_it_lent_comes_back() {
    let mut e = Env::launched(loans());
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    let (key, other, r) = (Keypair::new(), Keypair::new(), e.relayer.insecure_clone());
    let k = key.pubkey();
    let lent = e.borrow_ok(got / 2, &key);
    let (mint, signed) = (e.mint, repay_terms(&e.mint, &k));
    // a lamport short or over, paid in tokens, or into another coin's vault
    for sol in [lent - 1, lent + 1] {
        e.fails(&[e.repay_ix(sol, &k, 0)], &[&r, &key], "BadPayment");
    }
    e.fails(&[e.repay_as_is(e.token_payment(got / 4).signing(signed), &k, 0)], &[&r, &key], "TokensStayInRing");
    let elsewhere = vault_of(&e.mints[0]);
    e.fails(&[e.repay_as_is(e.sol_payment_to(lent, elsewhere).signing(signed), &k, 0)], &[&r, &key], "BadPayment");
    // unsigned, signed for another key or coin, or as the borrow
    e.fails(&[e.repay_as_is(e.sol_payment(lent), &k, 0)], &[&r, &key], "TermsNotSigned");
    for t in [repay_terms(&mint, &other.pubkey()), repay_terms(&e.mints[0], &k), borrow_terms(&mint, &e.tree, e.stake_fee, &recipient(6), &k)] {
        e.fails(&[e.repay_as_is(e.sol_payment(lent).signing(t), &k, 0)], &[&r, &key], "TermsNotSigned");
    }
    // only its key ends it, sent by a relayer the config trusts, the relay fee capped
    let mut ix = e.repay_ix(lent, &k, 0);
    ix.accounts[5].is_signer = false;
    e.relay_fails(ix, "AccountNotSigner");
    let mut ix = e.repay_ix(lent, &k, 0);
    ix.accounts[5].pubkey = other.pubkey();
    e.fails(&[ix], &[&r, &other], "ConstraintSeeds");
    e.fails(&[e.repay_ix(lent, &k, MAX_RELAY_FEE + 1)], &[&r, &key], "BadRelayFee");
    let stranger = Keypair::new();
    e.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let mut ix = e.repay_ix(lent, &k, 0);
    ix.accounts[14].pubkey = stranger.pubkey();
    e.fails(&[ix], &[&stranger, &r, &key], "NotRelayer");
    // none of that moved anything. Then it ends and its gone
    e.check_books();
    assert_eq!(e.repay_ok(&key, 10_000), lent);
    e.fails(&[e.repay_ix(lent, &k, 0)], &[&r, &key], "AccountNotInitialized");
}

#[test]
fn what_a_token_borrows_only_goes_up_and_every_holder_can_borrow_on_everything() {
    let mut e = Env::launched(loans());
    let who = e.relayer.insecure_clone();
    let mut last = (0, math::TOTAL_SUPPLY);
    let (mut held, mut open) = (vec![], vec![]);
    for (i, sol) in [3, 25, 1, 9, 14, 2].into_iter().enumerate() {
        held.push(e.buy_paying(sol * SOL, REWARDS_FEE));
        lending_held_up(&e, &mut last);
        if i % 2 == 1 {
            let (part, key) = (held[i - 1] / 3, Keypair::new());
            e.borrow_ok(part, &key);
            held[i - 1] -= part;
            open.push(key);
            lending_held_up(&e, &mut last);
        }
    }
    // one pays back and its tokens are free again
    let key = open.remove(1);
    let tokens = e.loan_account(&key.pubkey()).tokens;
    e.repay_ok(&key, 0);
    held.push(tokens);
    lending_held_up(&e, &mut last);
    let part = held[1] / 2;
    e.sell_paying(part, REWARDS_FEE);
    held[1] -= part;
    held.push(e.buy_paying(150 * SOL, REWARDS_FEE));
    assert!(e.curve().bonded);
    for t in [30, 120, 300] {
        e.boost_ok(&who, t);
        lending_held_up(&e, &mut last);
    }
    assert_eq!(held.iter().sum::<u64>(), e.ring_tokens());
    // everyone borrows on all of it, two goes each, and the pot always has it
    let mut kept = 0;
    for h in held {
        for part in [h / 2, h - h / 2] {
            let r = e.curve().tail.rewards;
            match math::loan(r.held, r.paid, e.mint_account().supply, part) {
                Ok(_) => {
                    let key = Keypair::new();
                    e.borrow_ok(part, &key);
                    open.push(key);
                }
                Err(_) => kept += part,
            }
            lending_held_up(&e, &mut last);
        }
    }
    assert_eq!(e.ring_tokens(), kept);
    assert!(e.curve().tail.rewards.held > 0);
    // and every loan can still be paid back, which leaves the pot with all that came in
    let came = e.curve().tail.rewards.held + e.curve().tail.rewards.paid;
    for key in open {
        e.repay_ok(&key, 0);
        lending_held_up(&e, &mut last);
    }
    let r = e.curve().tail.rewards;
    assert_eq!((r.held, r.paid, r.staked, r.stakes), (came, 0, 0, 0));
}

#[test]
fn a_loans_coin_takes_no_stakes_or_hand_ins_has_no_creator_and_its_first_buy_feeds_the_pot() {
    let mut e = Env::new();
    let q = math::buy(&math::Reserves { fee_bps: REWARDS_FEE, ..math::Reserves::start() }, SOL).unwrap();
    let part = math::rewards_part(q.fee, REWARDS_FEE);
    e.create_buying(SOL, loans());
    let c = e.curve();
    assert_eq!((c.tail.rewards.kind, c.fees_owed, c.tail.rewards.held), (LOANS, q.fee - part, part));
    e.check_books();
    let (key, r) = (Keypair::new(), e.relayer.insecure_clone());
    e.keyed_fails(e.stake_ix(MIN_STAKE, &key.pubkey(), chain(&records(20, 2))[0]), &key, "NotForHolders");
    e.relay_fails(e.hand_in_ix(MIN_STAKE, 0, recipient(5)), "NoFloor");
    e.fails(&[e.claim_creator_ix(&key.pubkey(), &r.pubkey(), recipient(9), 0)], &[&r, &key], "NotCreator");
}

#[cfg(feature = "devnet")]
#[test]
fn a_coin_with_loans_open_doesnt_close() {
    let mut e = Env::launched(loans());
    let got = e.buy_paying(10 * SOL, REWARDS_FEE);
    let key = Keypair::new();
    e.borrow_ok(got, &key);
    let (a, mint, to) = (e.authority.insecure_clone(), e.mint, Pubkey::new_unique());
    e.fails(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a], "StakesOpen");
    e.repay_ok(&key, 0);
    e.ok(&[e.close_ix(&a.pubkey(), &mint, &to)], &[&a]);
}

#[test]
fn loans_compute_units_leave_room_for_the_pool() {
    let mut e = Env::launched(loans());
    let got = e.buy_paying(40 * SOL, REWARDS_FEE);
    let r = e.relayer.insecure_clone();
    let (a, b) = (Keypair::new_from_array([0x71; 32]), Keypair::new_from_array([0x72; 32]));
    e.fund_loan(&a.pubkey(), e.loan_rent() + e.stake_fee);
    let curve = e.keyed(e.borrow_ix(got / 4, &a.pubkey(), 0), &a).unwrap().compute_units_consumed;
    e.relay_ok(e.buy_ix(200 * SOL, 0, recipient(3), Some(recipient(4))));
    assert!(e.curve().bonded);
    e.fund_loan(&b.pubkey(), e.loan_rent() + e.stake_fee);
    let pool = e.keyed(e.borrow_ix(got / 4, &b.pubkey(), 0), &b).unwrap().compute_units_consumed;
    let owed = e.loan_account(&a.pubkey()).owed;
    let repay = e.ok(&[e.repay_ix(owed, &a.pubkey(), 0)], &[&r, &a]).compute_units_consumed;
    println!("compute units with the mock pool: borrow {curve}, in the pool {pool}, repay {repay}");
    assert!(curve < 85_000 && pool < 85_000 && repay < 80_000);
}

mod pair;

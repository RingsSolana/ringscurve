//! Fake Raydium CPMM for rings_curve's litesvm tests, at a test address. Takes `swap_base_input` as is (data and
//! the 13 accounts) and swaps constant product on the two vaults it's given, fee off the input like CPMM.
//!
//! accounts: [payer, authority, amm config, pool state, input acct, output acct, input vault, output vault,
//!   input token program, output token program, input mint, output mint, observation]
//! Vaults are owned by the ["auth"] pda. Pool state is ours: byte 0 = mode, 1..3 = fee bps. Bad modes for the
//! tests: 1 takes half the input, 2 pays half the output, 3 pays nothing.
//! Refuses to run when anything but the payer signs, so the tests see the curve only ever signs as its route.
#![allow(unexpected_cfgs)]

use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    entrypoint::ProgramResult,
    program::{invoke, invoke_signed},
    program_error::ProgramError,
};
use anchor_spl::token::spl_token;

pub const SWAP_BASE_INPUT: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
pub const AUTH_SEED: &[u8] = b"auth";

#[cfg(not(feature = "no-entrypoint"))]
anchor_lang::solana_program::entrypoint!(process);

fn amount(a: &AccountInfo) -> std::result::Result<u128, ProgramError> {
    let d = a.try_borrow_data()?;
    let b = d.get(64..72).ok_or(ProgramError::InvalidAccountData)?;
    Ok(u64::from_le_bytes(b.try_into().unwrap()) as u128)
}

pub fn process(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    if data.get(..8) != Some(&SWAP_BASE_INPUT[..]) || accounts.len() < 13 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let arg = |o: usize| data.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or(ProgramError::InvalidInstructionData);
    let (amount_in, min_out) = (arg(8)?, arg(16)?);
    let [payer, auth, _, pool, input, output, in_vault, out_vault, in_program, out_program, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !payer.is_signer || accounts.iter().filter(|a| a.is_signer).count() != 1 {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let (expected, bump) = Pubkey::find_program_address(&[AUTH_SEED], program_id);
    if *auth.key != expected || pool.owner != program_id {
        return Err(ProgramError::InvalidAccountData);
    }
    let (mode, fee_bps) = {
        let d = pool.try_borrow_data()?;
        (d[0], u16::from_le_bytes([d[1], d[2]]) as u128)
    };
    let taken = if mode == 1 { amount_in / 2 } else { amount_in };
    let net = taken as u128 - (taken as u128 * fee_bps).div_ceil(10_000);
    let (x, y) = (amount(in_vault)?, amount(out_vault)?);
    let mut out = (net * y / (x + net)) as u64;
    match mode {
        2 => out /= 2,
        3 => out = 0,
        _ => {}
    }
    // under minimum_amount_out
    if out < min_out {
        return Err(ProgramError::Custom(1));
    }
    invoke(
        &spl_token::instruction::transfer(in_program.key, input.key, in_vault.key, payer.key, &[], taken)?,
        &[input.clone(), in_vault.clone(), payer.clone(), in_program.clone()],
    )?;
    if out > 0 {
        invoke_signed(
            &spl_token::instruction::transfer(out_program.key, out_vault.key, output.key, auth.key, &[], out)?,
            &[out_vault.clone(), output.clone(), auth.clone(), out_program.clone()],
            &[&[AUTH_SEED, &[bump]]],
        )?;
    }
    msg!("swap {} for {}", taken, out);
    Ok(())
}

//! Fake Helius shielded pool for rings_curve's litesvm tests, loaded at the real pool address. Only knows one ring
//! (rings_curve's ring config) and just moves what a ring deposit or transfer would move.
//!
//! tag: accounts
//!   7  create spl interface: [authority, protocol config, asset counter, registry, mint, vault, system, token program]
//!      opens the ["vault", mint] pda as the "auth" pda's token acct, authority pays
//!   8  create ring config: [payer, protocol config, ring config, system], data = program id + authority
//!   18 ring deposit, rings_curve's layout: [tree, depositor, ring config, pool, system, pool SOL]
//!      or for tokens [tree, depositor, ring config, pool, token program, mint, source, pool tokens].
//!      logs the amount and owner utxo hash (as a base58 key)
//!   19 ring transfer, pool layout, only read up to the public legs: [payer, tree, pool, system, ring config] then
//!      one group per leg in order, same as the pool's settlement groups:
//!        SOL out     [pool SOL, recipient]
//!        tokens in   [mint, pool tokens, source authority, source, token program]
//!        tokens out  [auth, mint, pool tokens, recipient, token program], pool tokens owned by the "auth" pda
#![allow(unexpected_cfgs)]

use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    entrypoint::ProgramResult,
    program::{invoke, invoke_signed},
    program_error::ProgramError,
    system_instruction,
};
use anchor_spl::token::spl_token;

pub const RING_CONFIG: Pubkey = pubkey!("2KXWKvDunyWRzFhDAVr9q7KVLJBGzary1sr7HoaYb6zm");
pub const AUTH_SEED: &[u8] = b"auth";
pub const VAULT_SEED: &[u8] = b"vault";
pub const RING_CONFIG_SIZE: u64 = 69;

#[cfg(not(feature = "no-entrypoint"))]
anchor_lang::solana_program::entrypoint!(process);

pub fn process(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let at = |i: usize| accounts.get(i).ok_or(ProgramError::NotEnoughAccountKeys);
    let ring_signs = |i: usize| accounts.get(i).is_some_and(|a| a.is_signer && *a.key == RING_CONFIG);
    let amount_at = |o: usize| data.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or(ProgramError::InvalidInstructionData);
    match data.first() {
        Some(7) => {
            let (authority, mint, vault, system, token_program) = (at(0)?, at(4)?, at(5)?, at(6)?, at(7)?);
            if !authority.is_signer {
                return Err(ProgramError::MissingRequiredSignature);
            }
            let (expected, bump) = Pubkey::find_program_address(&[VAULT_SEED, mint.key.as_ref()], program_id);
            if *vault.key != expected {
                return Err(ProgramError::InvalidSeeds);
            }
            let (auth, _) = Pubkey::find_program_address(&[AUTH_SEED], program_id);
            let rent = Rent::get()?.minimum_balance(165);
            invoke_signed(
                &system_instruction::create_account(authority.key, vault.key, rent, 165, token_program.key),
                &[authority.clone(), vault.clone(), system.clone()],
                &[&[VAULT_SEED, mint.key.as_ref(), &[bump]]],
            )?;
            invoke(
                &spl_token::instruction::initialize_account3(token_program.key, vault.key, mint.key, &auth)?,
                &[vault.clone(), mint.clone(), token_program.clone()],
            )
        }
        Some(8) => {
            if !ring_signs(2) {
                return Err(ProgramError::MissingRequiredSignature);
            }
            let (payer, ring, system) = (at(0)?, at(2)?, at(3)?);
            let rent = Rent::get()?.minimum_balance(RING_CONFIG_SIZE as usize);
            invoke(
                &system_instruction::create_account(payer.key, ring.key, rent, RING_CONFIG_SIZE, program_id),
                &[payer.clone(), ring.clone(), system.clone()],
            )?;
            ring.try_borrow_mut_data()?[1..65].copy_from_slice(data.get(1..65).ok_or(ProgramError::InvalidInstructionData)?);
            Ok(())
        }
        Some(18) => {
            if !ring_signs(2) || !at(1)?.is_signer {
                return Err(ProgramError::MissingRequiredSignature);
            }
            let spl = data.get(2) == Some(&1);
            let record = if spl { 6 } else { 5 };
            let amount = amount_at(record + 64)?;
            let owner: [u8; 32] = data.get(record + 32..record + 64).ok_or(ProgramError::InvalidInstructionData)?.try_into().unwrap();
            msg!("ring deposit {} for {}", amount, Pubkey::new_from_array(owner));
            let depositor = at(1)?;
            if spl {
                let (token_program, from, to) = (at(4)?, at(6)?, at(7)?);
                invoke(
                    &spl_token::instruction::transfer(token_program.key, from.key, to.key, depositor.key, &[], amount)?,
                    &[from.clone(), to.clone(), depositor.clone(), token_program.clone()],
                )
            } else {
                let (system, to) = (at(4)?, at(5)?);
                invoke(&system_instruction::transfer(depositor.key, to.key, amount), &[depositor.clone(), to.clone(), system.clone()])
            }
        }
        Some(19) => {
            if !ring_signs(4) || !at(0)?.is_signer {
                return Err(ProgramError::MissingRequiredSignature);
            }
            let legs = 1 + 8 + 33 + 16;
            let n = *data.get(legs).ok_or(ProgramError::InvalidInstructionData)?;
            let (mut o, mut group) = (legs + 1, 5);
            let (_, bump) = Pubkey::find_program_address(&[AUTH_SEED], program_id);
            for _ in 0..n {
                let kind = *data.get(o).ok_or(ProgramError::InvalidInstructionData)?;
                let amount = amount_at(o + 1)?;
                o += if kind >= 2 { 10 } else { 9 };
                match kind {
                    1 => {
                        let (from, to) = (at(group)?, at(group + 1)?);
                        **from.try_borrow_mut_lamports()? = from.lamports().checked_sub(amount).ok_or(ProgramError::InsufficientFunds)?;
                        **to.try_borrow_mut_lamports()? += amount;
                        group += 2;
                    }
                    2 => {
                        let (to, authority, from, token_program) = (at(group + 1)?, at(group + 2)?, at(group + 3)?, at(group + 4)?);
                        invoke(
                            &spl_token::instruction::transfer(token_program.key, from.key, to.key, authority.key, &[], amount)?,
                            &[from.clone(), to.clone(), authority.clone(), token_program.clone()],
                        )?;
                        group += 5;
                    }
                    3 => {
                        let (auth, from, to, token_program) = (at(group)?, at(group + 2)?, at(group + 3)?, at(group + 4)?);
                        invoke_signed(
                            &spl_token::instruction::transfer(token_program.key, from.key, to.key, auth.key, &[], amount)?,
                            &[from.clone(), to.clone(), auth.clone(), token_program.clone()],
                            &[&[AUTH_SEED, &[bump]]],
                        )?;
                        group += 5;
                    }
                    _ => return Err(ProgramError::InvalidInstructionData),
                }
            }
            Ok(())
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

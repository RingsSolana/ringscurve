//! test only: cpi's into the program in account 0 with the rest of the acounts, data passed on as is.
//! lets `rings_curve`'s litesvm tests check what refuses to run under a cpi (exit for one)
#![allow(unexpected_cfgs)]

use anchor_lang::prelude::*;
use anchor_lang::solana_program::{entrypoint::ProgramResult, instruction::Instruction, program::invoke};

#[cfg(not(feature = "no-entrypoint"))]
anchor_lang::solana_program::entrypoint!(process);

/// Passes `data` on to the program in account 0.
///
/// # Errors
/// Whatever that program fails with.
pub fn process(_: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let metas = accounts[1..].iter().map(|a| AccountMeta { pubkey: *a.key, is_signer: a.is_signer, is_writable: a.is_writable }).collect();
    invoke(&Instruction { program_id: *accounts[0].key, accounts: metas, data: data.to_vec() }, accounts)
}

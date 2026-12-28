//! IDL entries for the three types with hand-written codecs, only built with `idl-build`. Launch and Tail leave
//! unset parts out, so they're marked custom: a plain borsh coder can't read or write them.

use super::{Launch, Pair, Relayers, Rewards, Tail};
use anchor_lang::idl::build::IdlBuild;
use anchor_lang::idl::types::{IdlDefinedFields, IdlField, IdlSerialization, IdlType, IdlTypeDef, IdlTypeDefTy};
use std::collections::BTreeMap;

fn field(name: &str, ty: IdlType) -> IdlField {
    IdlField { name: name.into(), docs: vec![], ty }
}

fn defined<T: IdlBuild>() -> IdlType {
    IdlType::Defined { name: T::get_full_path(), generics: vec![] }
}

fn insert<T: IdlBuild>(types: &mut BTreeMap<String, IdlTypeDef>) {
    if let Some(ty) = T::create_type() {
        types.insert(T::get_full_path(), ty);
        T::insert_types(types);
    }
}

fn type_def<T: IdlBuild>(doc: &str, serialization: IdlSerialization, fields: IdlDefinedFields) -> Option<IdlTypeDef> {
    Some(IdlTypeDef {
        name: T::get_full_path(),
        docs: vec![doc.into()],
        serialization,
        repr: None,
        generics: vec![],
        ty: IdlTypeDefTy::Struct { fields: Some(fields) },
    })
}

fn custom() -> IdlSerialization {
    IdlSerialization::Custom("unset parts left out".into())
}

impl IdlBuild for Launch {
    fn create_type() -> Option<IdlTypeDef> {
        type_def::<Self>(
            "In this order: fee_bps and seconds (left out when both are 0 and no payee follows), the payee kind \
             (left out for no rewards), key (creator coins only), extra_bps (left out when 0).",
            custom(),
            IdlDefinedFields::Named(vec![
                field("fee_bps", IdlType::U16),
                field("seconds", IdlType::U32),
                field("kind", IdlType::U8),
                field("key", IdlType::Pubkey),
                field("extra_bps", IdlType::U16),
            ]),
        )
    }
}

impl IdlBuild for Tail {
    fn create_type() -> Option<IdlTypeDef> {
        type_def::<Self>(
            "In this order: fee_bps and seconds (left out when both are 0 and nothing follows), rewards (left out \
             when all 0 and there's no pair), pair (pair coins only).",
            custom(),
            IdlDefinedFields::Named(vec![
                field("fee_bps", IdlType::U16),
                field("seconds", IdlType::U32),
                field("rewards", defined::<Rewards>()),
                field("pair", defined::<Pair>()),
            ]),
        )
    }

    fn insert_types(types: &mut BTreeMap<String, IdlTypeDef>) {
        insert::<Rewards>(types);
        insert::<Pair>(types);
    }
}

impl IdlBuild for Relayers {
    fn create_type() -> Option<IdlTypeDef> {
        type_def::<Self>(
            "Relayers set_relayers lists next to ours. Configs from before the list end at bump, that reads as none.",
            IdlSerialization::Borsh,
            IdlDefinedFields::Tuple(vec![IdlType::Vec(Box::new(IdlType::Pubkey))]),
        )
    }
}

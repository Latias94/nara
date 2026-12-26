//! Frozen canonical binary wire formats `NDLG v1` and `NQST v1`.
//!
//! Both formats enforce:
//! - 12-byte header: 4-byte magic (`NDLG` or `NQST`), `u16` version (`1`), `u16` flags (`0`),
//!   `u32` reserved (`0`).
//! - Bounded counts with pre-allocation checks (`ByteReader::reserve_vec`).
//! - Canonical ascending ID ordering (nodes by `node.id`, quests by `quest_id`, command args by key).
//! - Exact UTF-8 and EOF consumption checks.
//! - Shared semantic validation with RON authoring (including static cycle checks).

use std::collections::BTreeMap;

use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};
use thiserror::Error;

use crate::{
    blackboard::{
        CompareOp, NarrativeCommand, NarrativeCondition, NarrativeMutation, NarrativeValue,
    },
    dialogue::{
        DialogueChoiceOption, DialogueGraphAsset, DialogueNode, DialogueNodeKind,
        DialogueValidationError, NarrativeArgSource,
    },
    limits::{
        MAX_COMMAND_ARGS, MAX_CONDITION_CHILDREN, MAX_CONDITION_DEPTH, MAX_DIALOGUE_NODES,
        MAX_ID_BYTES, MAX_MUTATIONS_PER_NODE, MAX_NDLG_BYTES, MAX_NODE_ARGS, MAX_NODE_CHOICES,
        MAX_NQST_BYTES, MAX_QUEST_PREREQUISITES, MAX_QUEST_REWARD_COMMANDS, MAX_QUEST_STAGES,
        MAX_QUESTS, MAX_STAGE_OBJECTIVES, MAX_STRING_BYTES,
    },
    quest::{QuestCatalogAsset, QuestDef, QuestObjectiveDef, QuestStageDef, QuestValidationError},
};

/// Wire magic for cooked dialogue graphs (`NDLG` v1).
pub const NDLG_MAGIC: &[u8; 4] = b"NDLG";

/// Wire magic for cooked quest catalogs (`NQST` v1).
pub const NQST_MAGIC: &[u8; 4] = b"NQST";

/// Wire version for `NDLG v1` and `NQST v1`.
pub const NARRATIVE_WIRE_VERSION: u16 = 1;

/// Errors returned while encoding or decoding `NDLG v1` or `NQST v1` payloads.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeCodecError {
    #[error("wire error: {0}")]
    Wire(#[from] WireError),
    #[error("invalid narrative payload: {0}")]
    Invalid(&'static str),
    #[error("unsupported narrative wire flags {0:#06x}")]
    UnsupportedFlags(u16),
    #[error("non-zero reserved header field {0:#010x}")]
    NonZeroReserved(u32),
    #[error("unknown wire tag {tag} for {kind}")]
    UnknownTag { kind: &'static str, tag: u8 },
    #[error("dialogue validation failed: {0}")]
    DialogueValidation(#[from] DialogueValidationError),
    #[error("quest validation failed: {0}")]
    QuestValidation(#[from] QuestValidationError),
}

type Result<T> = std::result::Result<T, NarrativeCodecError>;

impl DialogueGraphAsset {
    /// Encodes this validated dialogue graph into canonical `NDLG v1` binary wire bytes.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        Ok(encode_dialogue_parts(
            self.graph_id(),
            self.entry_node(),
            self.nodes(),
        )?)
    }

    /// Decodes and validates a cooked `NDLG v1` payload.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        let mut reader = ByteReader::bounded(bytes, MAX_NDLG_BYTES)?;
        read_header(&mut reader, NDLG_MAGIC)?;
        let graph_id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let entry_node = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let node_count = reader.checked_count(MAX_DIALOGUE_NODES, 5)?;
        let mut nodes = reader.reserve_vec::<DialogueNode>(node_count, MAX_DIALOGUE_NODES, 5)?;
        for _ in 0..node_count {
            let id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
            if nodes.last().is_some_and(|prev| prev.id >= id) {
                return Err(NarrativeCodecError::Invalid(
                    "dialogue node IDs must be strictly sorted and unique",
                ));
            }
            let kind = read_dialogue_node_kind(&mut reader)?;
            nodes.push(DialogueNode { id, kind });
        }
        reader.finish()?;
        Ok(Self::from_canonical_wire(
            graph_id, entry_node, nodes, bytes,
        )?)
    }
}

impl QuestCatalogAsset {
    /// Encodes this validated quest catalog into canonical `NQST v1` binary wire bytes.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        Ok(encode_quest_parts(self.catalog_id(), self.quests())?)
    }

    /// Decodes and validates a cooked `NQST v1` payload.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        let mut reader = ByteReader::bounded(bytes, MAX_NQST_BYTES)?;
        read_header(&mut reader, NQST_MAGIC)?;
        let catalog_id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let quest_count = reader.checked_count(MAX_QUESTS, 16)?;
        let mut quests = reader.reserve_vec::<QuestDef>(quest_count, MAX_QUESTS, 16)?;
        for _ in 0..quest_count {
            let quest = read_quest_def(&mut reader)?;
            if quests
                .last()
                .is_some_and(|prev| prev.quest_id >= quest.quest_id)
            {
                return Err(NarrativeCodecError::Invalid(
                    "quest IDs must be strictly sorted and unique",
                ));
            }
            quests.push(quest);
        }
        reader.finish()?;
        Ok(Self::from_canonical_wire(catalog_id, quests, bytes)?)
    }
}

pub(crate) fn encode_dialogue_parts(
    graph_id: &str,
    entry_node: &str,
    nodes: &[DialogueNode],
) -> std::result::Result<Vec<u8>, WireError> {
    let mut writer = BoundedByteWriter::new(MAX_NDLG_BYTES);
    write_header(&mut writer, NDLG_MAGIC)?;
    writer.put_str_u32(graph_id, MAX_ID_BYTES)?;
    writer.put_str_u32(entry_node, MAX_ID_BYTES)?;
    writer.put_len_u32(nodes.len())?;
    for node in nodes {
        writer.put_str_u32(&node.id, MAX_ID_BYTES)?;
        write_dialogue_node_kind(&mut writer, &node.kind)?;
    }
    Ok(writer.into_bytes())
}

pub(crate) fn encode_quest_parts(
    catalog_id: &str,
    quests: &[QuestDef],
) -> std::result::Result<Vec<u8>, WireError> {
    let mut writer = BoundedByteWriter::new(MAX_NQST_BYTES);
    write_header(&mut writer, NQST_MAGIC)?;
    writer.put_str_u32(catalog_id, MAX_ID_BYTES)?;
    writer.put_len_u32(quests.len())?;
    for quest in quests {
        write_quest_def(&mut writer, quest)?;
    }
    Ok(writer.into_bytes())
}

fn write_header(
    writer: &mut BoundedByteWriter,
    magic: &[u8; 4],
) -> std::result::Result<(), WireError> {
    writer.put_bytes(magic)?;
    writer.put_u16(NARRATIVE_WIRE_VERSION)?;
    writer.put_u16(0)?; // flags
    writer.put_u32(0)?; // reserved
    Ok(())
}

fn read_header(reader: &mut ByteReader<'_>, magic: &[u8; 4]) -> Result<()> {
    reader.expect_header(magic, NARRATIVE_WIRE_VERSION)?;
    let flags = reader.u16()?;
    if flags != 0 {
        return Err(NarrativeCodecError::UnsupportedFlags(flags));
    }
    let reserved = reader.u32()?;
    if reserved != 0 {
        return Err(NarrativeCodecError::NonZeroReserved(reserved));
    }
    Ok(())
}

fn write_opt_str(
    writer: &mut BoundedByteWriter,
    text: Option<&str>,
    max_len: usize,
) -> std::result::Result<(), WireError> {
    match text {
        Some(value) => {
            writer.put_bool(true)?;
            writer.put_str_u32(value, max_len)?;
        }
        None => writer.put_bool(false)?,
    }
    Ok(())
}

fn read_opt_str(reader: &mut ByteReader<'_>, max_len: usize) -> Result<Option<String>> {
    if reader.bool()? {
        Ok(Some(reader.str_u32(max_len)?.to_owned()))
    } else {
        Ok(None)
    }
}

fn write_value(
    writer: &mut BoundedByteWriter,
    value: &NarrativeValue,
) -> std::result::Result<(), WireError> {
    writer.put_u8(value.wire_tag())?;
    match value {
        NarrativeValue::Bool(v) => writer.put_bool(*v)?,
        NarrativeValue::Int(v) => writer.put_i64(*v)?,
        NarrativeValue::Text(v) => writer.put_str_u32(v, MAX_STRING_BYTES)?,
    }
    Ok(())
}

fn read_value(reader: &mut ByteReader<'_>) -> Result<NarrativeValue> {
    match reader.u8()? {
        0 => Ok(NarrativeValue::Bool(reader.bool()?)),
        1 => Ok(NarrativeValue::Int(reader.i64()?)),
        2 => Ok(NarrativeValue::Text(
            reader.str_u32(MAX_STRING_BYTES)?.to_owned(),
        )),
        tag => Err(NarrativeCodecError::UnknownTag {
            kind: "NarrativeValue",
            tag,
        }),
    }
}

fn write_arg_source(
    writer: &mut BoundedByteWriter,
    source: &NarrativeArgSource,
) -> std::result::Result<(), WireError> {
    match source {
        NarrativeArgSource::Literal(value) => {
            writer.put_u8(0)?;
            write_value(writer, value)?;
        }
        NarrativeArgSource::BlackboardKey(key) => {
            writer.put_u8(1)?;
            writer.put_str_u32(key, MAX_ID_BYTES)?;
        }
    }
    Ok(())
}

fn read_arg_source(reader: &mut ByteReader<'_>) -> Result<NarrativeArgSource> {
    match reader.u8()? {
        0 => Ok(NarrativeArgSource::Literal(read_value(reader)?)),
        1 => Ok(NarrativeArgSource::BlackboardKey(
            reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        )),
        tag => Err(NarrativeCodecError::UnknownTag {
            kind: "NarrativeArgSource",
            tag,
        }),
    }
}

fn write_opt_arg_source(
    writer: &mut BoundedByteWriter,
    source: Option<&NarrativeArgSource>,
) -> std::result::Result<(), WireError> {
    match source {
        Some(value) => {
            writer.put_bool(true)?;
            write_arg_source(writer, value)?;
        }
        None => writer.put_bool(false)?,
    }
    Ok(())
}

fn read_opt_arg_source(reader: &mut ByteReader<'_>) -> Result<Option<NarrativeArgSource>> {
    if reader.bool()? {
        Ok(Some(read_arg_source(reader)?))
    } else {
        Ok(None)
    }
}

fn write_args_vec(
    writer: &mut BoundedByteWriter,
    args: &[(String, NarrativeArgSource)],
) -> std::result::Result<(), WireError> {
    writer.put_len_u32(args.len())?;
    for (name, source) in args {
        writer.put_str_u32(name, MAX_ID_BYTES)?;
        write_arg_source(writer, source)?;
    }
    Ok(())
}

fn read_args_vec(reader: &mut ByteReader<'_>) -> Result<Vec<(String, NarrativeArgSource)>> {
    let count = reader.checked_count(MAX_NODE_ARGS, 6)?;
    let mut args = reader.reserve_vec(count, MAX_NODE_ARGS, 6)?;
    for _ in 0..count {
        let name = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let source = read_arg_source(reader)?;
        args.push((name, source));
    }
    Ok(args)
}

fn write_condition(
    writer: &mut BoundedByteWriter,
    condition: &NarrativeCondition,
    depth: usize,
) -> std::result::Result<(), WireError> {
    if depth > MAX_CONDITION_DEPTH {
        return Err(WireError::LimitExceeded {
            limit: MAX_CONDITION_DEPTH,
            actual: depth,
        });
    }
    match condition {
        NarrativeCondition::FlagSet(key) => {
            writer.put_u8(0)?;
            writer.put_str_u32(key, MAX_ID_BYTES)?;
        }
        NarrativeCondition::Equals { key, value } => {
            writer.put_u8(1)?;
            writer.put_str_u32(key, MAX_ID_BYTES)?;
            write_value(writer, value)?;
        }
        NarrativeCondition::NotEquals { key, value } => {
            writer.put_u8(2)?;
            writer.put_str_u32(key, MAX_ID_BYTES)?;
            write_value(writer, value)?;
        }
        NarrativeCondition::IntCompare { key, op, rhs } => {
            writer.put_u8(3)?;
            writer.put_str_u32(key, MAX_ID_BYTES)?;
            writer.put_u8(*op as u8)?;
            writer.put_i64(*rhs)?;
        }
        NarrativeCondition::All(children) => {
            writer.put_u8(4)?;
            writer.put_len_u32(children.len())?;
            for child in children {
                write_condition(writer, child, depth + 1)?;
            }
        }
        NarrativeCondition::Any(children) => {
            writer.put_u8(5)?;
            writer.put_len_u32(children.len())?;
            for child in children {
                write_condition(writer, child, depth + 1)?;
            }
        }
        NarrativeCondition::Not(inner) => {
            writer.put_u8(6)?;
            write_condition(writer, inner, depth + 1)?;
        }
    }
    Ok(())
}

fn read_condition(reader: &mut ByteReader<'_>, depth: usize) -> Result<NarrativeCondition> {
    if depth > MAX_CONDITION_DEPTH {
        return Err(NarrativeCodecError::Invalid(
            "condition nesting exceeds MAX_CONDITION_DEPTH",
        ));
    }
    match reader.u8()? {
        0 => Ok(NarrativeCondition::FlagSet(
            reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        )),
        1 => Ok(NarrativeCondition::Equals {
            key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
            value: read_value(reader)?,
        }),
        2 => Ok(NarrativeCondition::NotEquals {
            key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
            value: read_value(reader)?,
        }),
        3 => {
            let key = reader.str_u32(MAX_ID_BYTES)?.to_owned();
            let op_tag = reader.u8()?;
            let op = CompareOp::from_wire_tag(op_tag).ok_or(NarrativeCodecError::UnknownTag {
                kind: "CompareOp",
                tag: op_tag,
            })?;
            let rhs = reader.i64()?;
            Ok(NarrativeCondition::IntCompare { key, op, rhs })
        }
        4 => {
            let count = reader.checked_count(MAX_CONDITION_CHILDREN, 2)?;
            let mut children = reader.reserve_vec(count, MAX_CONDITION_CHILDREN, 2)?;
            for _ in 0..count {
                children.push(read_condition(reader, depth + 1)?);
            }
            Ok(NarrativeCondition::All(children))
        }
        5 => {
            let count = reader.checked_count(MAX_CONDITION_CHILDREN, 2)?;
            let mut children = reader.reserve_vec(count, MAX_CONDITION_CHILDREN, 2)?;
            for _ in 0..count {
                children.push(read_condition(reader, depth + 1)?);
            }
            Ok(NarrativeCondition::Any(children))
        }
        6 => Ok(NarrativeCondition::Not(Box::new(read_condition(
            reader,
            depth + 1,
        )?))),
        tag => Err(NarrativeCodecError::UnknownTag {
            kind: "NarrativeCondition",
            tag,
        }),
    }
}

fn write_opt_condition(
    writer: &mut BoundedByteWriter,
    condition: Option<&NarrativeCondition>,
) -> std::result::Result<(), WireError> {
    match condition {
        Some(cond) => {
            writer.put_bool(true)?;
            write_condition(writer, cond, 1)?;
        }
        None => writer.put_bool(false)?,
    }
    Ok(())
}

fn read_opt_condition(reader: &mut ByteReader<'_>) -> Result<Option<NarrativeCondition>> {
    if reader.bool()? {
        Ok(Some(read_condition(reader, 1)?))
    } else {
        Ok(None)
    }
}

fn write_mutations(
    writer: &mut BoundedByteWriter,
    mutations: &[NarrativeMutation],
) -> std::result::Result<(), WireError> {
    writer.put_len_u32(mutations.len())?;
    for mutation in mutations {
        match mutation {
            NarrativeMutation::Set { key, value } => {
                writer.put_u8(0)?;
                writer.put_str_u32(key, MAX_ID_BYTES)?;
                write_value(writer, value)?;
            }
            NarrativeMutation::Increment { key, delta } => {
                writer.put_u8(1)?;
                writer.put_str_u32(key, MAX_ID_BYTES)?;
                writer.put_i64(*delta)?;
            }
            NarrativeMutation::Clear { key } => {
                writer.put_u8(2)?;
                writer.put_str_u32(key, MAX_ID_BYTES)?;
            }
        }
    }
    Ok(())
}

fn read_mutations(reader: &mut ByteReader<'_>) -> Result<Vec<NarrativeMutation>> {
    let count = reader.checked_count(MAX_MUTATIONS_PER_NODE, 5)?;
    let mut mutations = reader.reserve_vec(count, MAX_MUTATIONS_PER_NODE, 5)?;
    for _ in 0..count {
        let mutation = match reader.u8()? {
            0 => NarrativeMutation::Set {
                key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                value: read_value(reader)?,
            },
            1 => NarrativeMutation::Increment {
                key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                delta: reader.i64()?,
            },
            2 => NarrativeMutation::Clear {
                key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
            },
            tag => {
                return Err(NarrativeCodecError::UnknownTag {
                    kind: "NarrativeMutation",
                    tag,
                });
            }
        };
        mutations.push(mutation);
    }
    Ok(mutations)
}

fn write_command(
    writer: &mut BoundedByteWriter,
    command: &NarrativeCommand,
) -> std::result::Result<(), WireError> {
    writer.put_str_u32(&command.id, MAX_ID_BYTES)?;
    writer.put_len_u32(command.args.len())?;
    for (key, value) in &command.args {
        writer.put_str_u32(key, MAX_ID_BYTES)?;
        write_value(writer, value)?;
    }
    Ok(())
}

fn read_command(reader: &mut ByteReader<'_>) -> Result<NarrativeCommand> {
    let id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
    let count = reader.checked_count(MAX_COMMAND_ARGS, 6)?;
    let mut args = BTreeMap::<String, NarrativeValue>::new();
    for _ in 0..count {
        let key = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        if args.last_key_value().is_some_and(|(last, _)| last >= &key) {
            return Err(NarrativeCodecError::Invalid(
                "command arg keys must be strictly sorted and unique",
            ));
        }
        let value = read_value(reader)?;
        args.insert(key, value);
    }
    Ok(NarrativeCommand { id, args })
}

fn write_dialogue_node_kind(
    writer: &mut BoundedByteWriter,
    kind: &DialogueNodeKind,
) -> std::result::Result<(), WireError> {
    match kind {
        DialogueNodeKind::Line {
            speaker_key,
            text_key,
            args,
            plural_count,
            next,
        } => {
            writer.put_u8(0)?;
            write_opt_str(writer, speaker_key.as_deref(), MAX_ID_BYTES)?;
            writer.put_str_u32(text_key, MAX_ID_BYTES)?;
            write_args_vec(writer, args)?;
            write_opt_arg_source(writer, plural_count.as_ref())?;
            writer.put_str_u32(next, MAX_ID_BYTES)?;
        }
        DialogueNodeKind::Choice {
            prompt_key,
            prompt_args,
            prompt_plural_count,
            options,
        } => {
            writer.put_u8(1)?;
            write_opt_str(writer, prompt_key.as_deref(), MAX_ID_BYTES)?;
            write_args_vec(writer, prompt_args)?;
            write_opt_arg_source(writer, prompt_plural_count.as_ref())?;
            writer.put_len_u32(options.len())?;
            for opt in options {
                writer.put_str_u32(&opt.choice_id, MAX_ID_BYTES)?;
                writer.put_str_u32(&opt.text_key, MAX_ID_BYTES)?;
                write_args_vec(writer, &opt.args)?;
                write_opt_arg_source(writer, opt.plural_count.as_ref())?;
                write_opt_condition(writer, opt.condition.as_ref())?;
                writer.put_str_u32(&opt.next, MAX_ID_BYTES)?;
            }
        }
        DialogueNodeKind::Branch {
            condition,
            then_node,
            else_node,
        } => {
            writer.put_u8(2)?;
            write_condition(writer, condition, 1)?;
            writer.put_str_u32(then_node, MAX_ID_BYTES)?;
            writer.put_str_u32(else_node, MAX_ID_BYTES)?;
        }
        DialogueNodeKind::Mutate { mutations, next } => {
            writer.put_u8(3)?;
            write_mutations(writer, mutations)?;
            writer.put_str_u32(next, MAX_ID_BYTES)?;
        }
        DialogueNodeKind::Command { command, next } => {
            writer.put_u8(4)?;
            write_command(writer, command)?;
            writer.put_str_u32(next, MAX_ID_BYTES)?;
        }
        DialogueNodeKind::Jump { target } => {
            writer.put_u8(5)?;
            writer.put_str_u32(target, MAX_ID_BYTES)?;
        }
        DialogueNodeKind::End => {
            writer.put_u8(6)?;
        }
    }
    Ok(())
}

fn read_dialogue_node_kind(reader: &mut ByteReader<'_>) -> Result<DialogueNodeKind> {
    match reader.u8()? {
        0 => Ok(DialogueNodeKind::Line {
            speaker_key: read_opt_str(reader, MAX_ID_BYTES)?,
            text_key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
            args: read_args_vec(reader)?,
            plural_count: read_opt_arg_source(reader)?,
            next: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        }),
        1 => {
            let prompt_key = read_opt_str(reader, MAX_ID_BYTES)?;
            let prompt_args = read_args_vec(reader)?;
            let prompt_plural_count = read_opt_arg_source(reader)?;
            let opt_count = reader.checked_count(MAX_NODE_CHOICES, 16)?;
            let mut options = reader.reserve_vec(opt_count, MAX_NODE_CHOICES, 16)?;
            for _ in 0..opt_count {
                options.push(DialogueChoiceOption {
                    choice_id: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                    text_key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                    args: read_args_vec(reader)?,
                    plural_count: read_opt_arg_source(reader)?,
                    condition: read_opt_condition(reader)?,
                    next: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                });
            }
            Ok(DialogueNodeKind::Choice {
                prompt_key,
                prompt_args,
                prompt_plural_count,
                options,
            })
        }
        2 => Ok(DialogueNodeKind::Branch {
            condition: read_condition(reader, 1)?,
            then_node: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
            else_node: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        }),
        3 => Ok(DialogueNodeKind::Mutate {
            mutations: read_mutations(reader)?,
            next: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        }),
        4 => Ok(DialogueNodeKind::Command {
            command: read_command(reader)?,
            next: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        }),
        5 => Ok(DialogueNodeKind::Jump {
            target: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
        }),
        6 => Ok(DialogueNodeKind::End),
        tag => Err(NarrativeCodecError::UnknownTag {
            kind: "DialogueNodeKind",
            tag,
        }),
    }
}

fn write_quest_def(
    writer: &mut BoundedByteWriter,
    quest: &QuestDef,
) -> std::result::Result<(), WireError> {
    writer.put_str_u32(&quest.quest_id, MAX_ID_BYTES)?;
    writer.put_str_u32(&quest.title_key, MAX_ID_BYTES)?;
    writer.put_str_u32(&quest.description_key, MAX_ID_BYTES)?;
    writer.put_len_u32(quest.prerequisites.len())?;
    for prereq in &quest.prerequisites {
        writer.put_str_u32(prereq, MAX_ID_BYTES)?;
    }
    writer.put_bool(quest.auto_start)?;
    write_opt_condition(writer, quest.start_condition.as_ref())?;
    writer.put_len_u32(quest.stages.len())?;
    for stage in &quest.stages {
        writer.put_str_u32(&stage.stage_id, MAX_ID_BYTES)?;
        writer.put_str_u32(&stage.title_key, MAX_ID_BYTES)?;
        writer.put_len_u32(stage.objectives.len())?;
        for obj in &stage.objectives {
            writer.put_str_u32(&obj.objective_id, MAX_ID_BYTES)?;
            writer.put_str_u32(&obj.description_key, MAX_ID_BYTES)?;
            writer.put_i64(obj.target_count)?;
            write_opt_str(writer, obj.progress_key.as_deref(), MAX_ID_BYTES)?;
            write_args_vec(writer, &obj.args)?;
            write_opt_arg_source(writer, obj.plural_count.as_ref())?;
        }
        write_opt_condition(writer, stage.completion_condition.as_ref())?;
        write_opt_condition(writer, stage.failure_condition.as_ref())?;
        write_mutations(writer, &stage.on_enter)?;
        write_mutations(writer, &stage.on_complete)?;
    }
    write_opt_condition(writer, quest.completion_condition.as_ref())?;
    write_opt_condition(writer, quest.failure_condition.as_ref())?;
    write_mutations(writer, &quest.on_complete)?;
    write_mutations(writer, &quest.on_fail)?;
    writer.put_len_u32(quest.reward_commands.len())?;
    for cmd in &quest.reward_commands {
        write_command(writer, cmd)?;
    }
    Ok(())
}

fn read_quest_def(reader: &mut ByteReader<'_>) -> Result<QuestDef> {
    let quest_id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
    let title_key = reader.str_u32(MAX_ID_BYTES)?.to_owned();
    let description_key = reader.str_u32(MAX_ID_BYTES)?.to_owned();
    let prereq_count = reader.checked_count(MAX_QUEST_PREREQUISITES, 4)?;
    let mut prerequisites = reader.reserve_vec(prereq_count, MAX_QUEST_PREREQUISITES, 4)?;
    for _ in 0..prereq_count {
        prerequisites.push(reader.str_u32(MAX_ID_BYTES)?.to_owned());
    }
    let auto_start = reader.bool()?;
    let start_condition = read_opt_condition(reader)?;
    let stage_count = reader.checked_count(MAX_QUEST_STAGES, 16)?;
    let mut stages = reader.reserve_vec(stage_count, MAX_QUEST_STAGES, 16)?;
    for _ in 0..stage_count {
        let stage_id = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let stage_title_key = reader.str_u32(MAX_ID_BYTES)?.to_owned();
        let obj_count = reader.checked_count(MAX_STAGE_OBJECTIVES, 16)?;
        let mut objectives = reader.reserve_vec(obj_count, MAX_STAGE_OBJECTIVES, 16)?;
        for _ in 0..obj_count {
            objectives.push(QuestObjectiveDef {
                objective_id: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                description_key: reader.str_u32(MAX_ID_BYTES)?.to_owned(),
                target_count: reader.i64()?,
                progress_key: read_opt_str(reader, MAX_ID_BYTES)?,
                args: read_args_vec(reader)?,
                plural_count: read_opt_arg_source(reader)?,
            });
        }
        stages.push(QuestStageDef {
            stage_id,
            title_key: stage_title_key,
            objectives,
            completion_condition: read_opt_condition(reader)?,
            failure_condition: read_opt_condition(reader)?,
            on_enter: read_mutations(reader)?,
            on_complete: read_mutations(reader)?,
        });
    }
    let completion_condition = read_opt_condition(reader)?;
    let failure_condition = read_opt_condition(reader)?;
    let on_complete = read_mutations(reader)?;
    let on_fail = read_mutations(reader)?;
    let reward_count = reader.checked_count(MAX_QUEST_REWARD_COMMANDS, 8)?;
    let mut reward_commands = reader.reserve_vec(reward_count, MAX_QUEST_REWARD_COMMANDS, 8)?;
    for _ in 0..reward_count {
        reward_commands.push(read_command(reader)?);
    }
    Ok(QuestDef {
        quest_id,
        title_key,
        description_key,
        prerequisites,
        auto_start,
        start_condition,
        stages,
        completion_condition,
        failure_condition,
        on_complete,
        on_fail,
        reward_commands,
    })
}

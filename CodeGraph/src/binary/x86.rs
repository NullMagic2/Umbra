use super::{BinaryBasicBlock, BinaryInstruction, BinarySection};
use crate::{DependencyKind, DispatchKind, Resolution};
use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Formatter, Instruction, InstructionInfoFactory,
    NasmFormatter, OpAccess, OpKind, Register,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const MAX_FUNCTION_BYTES: usize = 64 * 1024;
const MAX_FUNCTION_INSTRUCTIONS: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub(crate) enum PendingTarget {
    Address(u64),
    Import(String),
    Name(String),
    Data(u64),
}

#[derive(Debug, Clone)]
pub(crate) struct PendingDependency {
    pub target: PendingTarget,
    pub kind: DependencyKind,
    pub dispatch: DispatchKind,
    pub resolution: Resolution,
}

#[derive(Debug, Clone)]
pub(crate) struct RecoveredLocal {
    pub stack_offset: i64,
    pub type_name: String,
    pub file_offset: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct RecoveredData {
    pub address: u64,
    pub type_name: String,
    pub file_offset: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct DecodedFunction {
    pub file_offset: usize,
    pub size: usize,
    pub instructions: Vec<BinaryInstruction>,
    pub basic_blocks: Vec<BinaryBasicBlock>,
    pub dependencies: Vec<PendingDependency>,
    pub locals: Vec<RecoveredLocal>,
    pub data: Vec<RecoveredData>,
}

/// Scan executable sections only for direct CALL targets. This is deliberately
/// a discovery pass, not a claim that every decoded byte is executable code.
/// Targets are accepted only when they land in an executable section.
pub(crate) fn discover_direct_call_targets(
    bytes: &[u8],
    sections: &[BinarySection],
    bitness: u32,
) -> BTreeSet<u64> {
    let mut targets = BTreeSet::new();

    for section in sections.iter().filter(|section| section.executable) {
        let start = section.file_offset as usize;
        let end = start
            .saturating_add(section.file_size as usize)
            .min(bytes.len());
        if start >= end {
            continue;
        }

        let mut decoder = Decoder::with_ip(
            bitness,
            &bytes[start..end],
            section.virtual_address,
            DecoderOptions::NONE,
        );
        while decoder.can_decode() {
            let instruction = decoder.decode();
            if instruction.flow_control() == FlowControl::Call {
                if let Some(target) = direct_branch_target(&instruction) {
                    if is_executable_address(sections, target) {
                        targets.insert(target);
                    }
                }
            }
        }
    }

    targets
}

pub(crate) fn decode_function(
    bytes: &[u8],
    sections: &[BinarySection],
    bitness: u32,
    start_address: u64,
    end_hint: Option<u64>,
    imports_by_iat: &HashMap<u64, String>,
) -> Option<DecodedFunction> {
    let section = sections
        .iter()
        .find(|section| section.executable && section.contains_va(start_address))?;
    let file_offset = va_to_file_offset(sections, start_address)?;
    let section_end = section
        .file_offset
        .saturating_add(section.file_size)
        .min(bytes.len() as u64) as usize;

    let hinted_bytes = end_hint
        .filter(|end| *end > start_address && section.contains_va(end.saturating_sub(1)))
        .map(|end| (end - start_address) as usize)
        .unwrap_or(MAX_FUNCTION_BYTES);
    let end = file_offset
        .saturating_add(hinted_bytes.min(MAX_FUNCTION_BYTES))
        .min(section_end)
        .min(bytes.len());
    if file_offset >= end {
        return None;
    }

    let mut decoder = Decoder::with_ip(
        bitness,
        &bytes[file_offset..end],
        start_address,
        DecoderOptions::NONE,
    );
    let mut formatter = NasmFormatter::new();
    formatter.options_mut().set_space_after_operand_separator(true);
    let mut info_factory = InstructionInfoFactory::new();

    let mut instructions = Vec::new();
    let mut dependencies = Vec::new();
    let mut locals_by_offset: BTreeMap<i64, RecoveredLocal> = BTreeMap::new();
    let mut data_by_address: BTreeMap<u64, RecoveredData> = BTreeMap::new();
    let mut block_starts = BTreeSet::from([start_address]);

    while decoder.can_decode() && instructions.len() < MAX_FUNCTION_INSTRUCTIONS {
        let instruction = decoder.decode();
        let instruction_address = instruction.ip();
        let instruction_offset = file_offset + (instruction_address - start_address) as usize;
        if instruction_offset >= bytes.len() {
            break;
        }

        let instruction_len = instruction.len();
        let byte_end = instruction_offset
            .saturating_add(instruction_len)
            .min(bytes.len());
        let mut text = String::new();
        formatter.format(&instruction, &mut text);
        instructions.push(BinaryInstruction {
            address: instruction_address,
            file_offset: instruction_offset,
            bytes: bytes[instruction_offset..byte_end].to_vec(),
            text,
        });

        let flow = instruction.flow_control();
        if matches!(flow, FlowControl::Call | FlowControl::IndirectCall) {
            dependencies.push(call_dependency(
                &instruction,
                sections,
                imports_by_iat,
                &mut info_factory,
            ));
        }

        if matches!(flow, FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch) {
            if let Some(target) = direct_branch_target(&instruction) {
                if target >= start_address && target < start_address.saturating_add((end - file_offset) as u64) {
                    block_starts.insert(target);
                }
            }
            if flow == FlowControl::ConditionalBranch {
                block_starts.insert(instruction.next_ip());
            }
        }

        // Recover simple memory-backed globals and EBP/RBP stack locals. We do
        // not invent addresses when an effective address requires unknown
        // register state.
        let info = info_factory.info(&instruction);
        for memory in info.used_memory() {
            let size = memory.memory_size().size();
            if size == 0 || memory.access() == OpAccess::NoMemAccess {
                continue;
            }
            let type_name = scalar_type_for_size(size);

            if matches!(memory.base(), Register::RBP | Register::EBP | Register::BP) {
                let displacement = memory.displacement() as i64;
                if displacement < 0 {
                    locals_by_offset
                        .entry(displacement)
                        .or_insert_with(|| RecoveredLocal {
                            stack_offset: displacement,
                            type_name: type_name.clone(),
                            file_offset: instruction_offset,
                        });
                }
                continue;
            }

            if let Some(address) = memory_virtual_address(memory, &instruction) {
                if imports_by_iat.contains_key(&address) {
                    continue;
                }
                if let Some(target_section) = sections.iter().find(|section| section.contains_va(address)) {
                    if !target_section.executable {
                        if let Some(target_offset) = va_to_file_offset(sections, address) {
                            data_by_address
                                .entry(address)
                                .or_insert_with(|| RecoveredData {
                                    address,
                                    type_name: type_name.clone(),
                                    file_offset: target_offset,
                                });
                            dependencies.push(PendingDependency {
                                target: PendingTarget::Data(address),
                                kind: dependency_kind_for_access(memory.access()),
                                dispatch: DispatchKind::Direct,
                                resolution: Resolution::Probable,
                            });
                        }
                    }
                }
            }
        }

        if flow == FlowControl::Return {
            break;
        }
    }

    let size = instructions
        .last()
        .map(|instruction| {
            instruction
                .file_offset
                .saturating_add(instruction.bytes.len())
                .saturating_sub(file_offset)
        })
        .unwrap_or(0);
    let function_end = start_address.saturating_add(size as u64);
    let basic_blocks = build_basic_blocks(&block_starts, start_address, function_end);

    Some(DecodedFunction {
        file_offset,
        size,
        instructions,
        basic_blocks,
        dependencies,
        locals: locals_by_offset.into_values().collect(),
        data: data_by_address.into_values().collect(),
    })
}

fn call_dependency(
    instruction: &Instruction,
    sections: &[BinarySection],
    imports_by_iat: &HashMap<u64, String>,
    info_factory: &mut InstructionInfoFactory,
) -> PendingDependency {
    if instruction.flow_control() == FlowControl::Call {
        if let Some(address) = direct_branch_target(instruction) {
            return PendingDependency {
                target: PendingTarget::Address(address),
                kind: DependencyKind::Call,
                dispatch: DispatchKind::Direct,
                resolution: if is_executable_address(sections, address) {
                    Resolution::Exact
                } else {
                    Resolution::Probable
                },
            };
        }
    }

    let info = info_factory.info(instruction);
    for memory in info.used_memory() {
        if let Some(address) = memory_virtual_address(memory, instruction) {
            if let Some(name) = imports_by_iat.get(&address) {
                return PendingDependency {
                    target: PendingTarget::Import(name.clone()),
                    kind: DependencyKind::Call,
                    dispatch: DispatchKind::Indirect,
                    resolution: Resolution::Exact,
                };
            }
        }
    }

    PendingDependency {
        target: PendingTarget::Name(format!("indirect_call_{:X}", instruction.ip())),
        kind: DependencyKind::Call,
        dispatch: DispatchKind::Indirect,
        resolution: Resolution::Unresolved,
    }
}

fn memory_virtual_address(memory: &iced_x86::UsedMemory, instruction: &Instruction) -> Option<u64> {
    let next_ip = instruction.next_ip();
    memory.virtual_address(0, |register, _element_index, _element_size| match register {
        Register::RIP | Register::EIP => Some(next_ip),
        // PE user-mode code uses a flat address space for these segments.
        Register::CS | Register::DS | Register::ES | Register::SS => Some(0),
        // FS/GS commonly address thread/process state, so zero would be a bad
        // static assumption. Other registers require runtime values too.
        _ => None,
    })
}

fn direct_branch_target(instruction: &Instruction) -> Option<u64> {
    match instruction.op0_kind() {
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
            Some(instruction.near_branch_target())
        }
        _ => None,
    }
}

fn dependency_kind_for_access(access: OpAccess) -> DependencyKind {
    match access {
        OpAccess::Write | OpAccess::CondWrite => DependencyKind::Write,
        OpAccess::ReadWrite | OpAccess::ReadCondWrite => DependencyKind::ReadWrite,
        _ => DependencyKind::Read,
    }
}

fn scalar_type_for_size(size: usize) -> String {
    match size {
        1 => "u8".into(),
        2 => "u16".into(),
        4 => "u32".into(),
        8 => "u64".into(),
        16 => "u128".into(),
        other => format!("[u8; {other}]"),
    }
}

fn build_basic_blocks(
    starts: &BTreeSet<u64>,
    function_start: u64,
    function_end: u64,
) -> Vec<BinaryBasicBlock> {
    if function_end <= function_start {
        return Vec::new();
    }

    let starts: Vec<u64> = starts
        .iter()
        .copied()
        .filter(|address| *address >= function_start && *address < function_end)
        .collect();
    let mut blocks = Vec::new();
    for (index, start) in starts.iter().copied().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(function_end);
        if end > start {
            blocks.push(BinaryBasicBlock {
                start_address: start,
                end_address: end,
            });
        }
    }
    blocks
}

pub(crate) fn is_executable_address(sections: &[BinarySection], address: u64) -> bool {
    sections
        .iter()
        .any(|section| section.executable && section.contains_va(address))
}

pub(crate) fn va_to_file_offset(sections: &[BinarySection], address: u64) -> Option<usize> {
    let section = sections.iter().find(|section| section.contains_va(address))?;
    let delta = address.checked_sub(section.virtual_address)?;
    if delta >= section.file_size {
        return None;
    }
    usize::try_from(section.file_offset.checked_add(delta)?).ok()
}

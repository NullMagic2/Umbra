use super::x86::{
    decode_function, discover_direct_call_targets, is_executable_address,
    DecodedFunction, PendingTarget,
};
use super::{
    BinaryArchitecture, BinaryDocument, BinaryExport, BinaryFormat, BinaryFunction, BinaryImport,
    BinaryMetadata, BinarySection,
};
use crate::{
    DependencyEdge, DependencyGraph, DependencyOrigin, DependencyTarget, DispatchKind, Error,
    FunctionInfo, ImportDependency, LanguageId, ModuleOutline, Resolution, Result, SourceSpan, Symbol,
    SymbolAddress, SymbolId, SymbolKind, TypeInfo,
};
use goblin::pe::PE;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
const MAX_RECOVERED_FUNCTIONS: usize = 50_000;

pub(crate) fn parse_pe(bytes: Vec<u8>) -> Result<BinaryDocument> {
    let pe = PE::parse(&bytes).map_err(|error| Error::BinaryParse(error.to_string()))?;
    let machine = pe.header.coff_header.machine;
    let architecture = match machine {
        IMAGE_FILE_MACHINE_I386 => BinaryArchitecture::X86,
        IMAGE_FILE_MACHINE_AMD64 => BinaryArchitecture::X86_64,
        other => BinaryArchitecture::Unknown(other),
    };
    let bitness = architecture.bitness().ok_or_else(|| {
        Error::UnsupportedBinaryArchitecture(format!("PE machine 0x{machine:04X}"))
    })?;

    let image_base = pe.image_base;
    let sections = parse_sections(&pe, image_base);
    let imports = parse_imports(&pe, image_base);
    let exports = parse_exports(&pe, image_base);
    let libraries: Vec<String> = pe.libraries.iter().map(|library| (*library).to_owned()).collect();
    let entry_rva = pe.entry as u64;
    let entry_point = image_base.saturating_add(entry_rva);
    let is_library = pe.is_lib;
    let image_name = pe.name.map(str::to_owned);

    let imports_by_iat: HashMap<u64, String> = imports
        .iter()
        .map(|import| (import.iat_address, format!("{}!{}", import.library, import.name)))
        .collect();

    let mut seeds = BTreeSet::new();
    if is_executable_address(&sections, entry_point) {
        seeds.insert(entry_point);
    }
    for export in &exports {
        if is_executable_address(&sections, export.address) {
            seeds.insert(export.address);
        }
    }
    seeds.extend(discover_direct_call_targets(&bytes, &sections, bitness));

    // Prevent pathological/corrupt images from turning a lightweight browser
    // into a whole-file recursive analyzer.
    let seeds: Vec<u64> = seeds.into_iter().take(MAX_RECOVERED_FUNCTIONS).collect();
    let export_names: HashMap<u64, String> = exports
        .iter()
        .map(|export| (export.address, export.name.clone()))
        .collect();

    let mut decoded_by_address: BTreeMap<u64, DecodedFunction> = BTreeMap::new();
    let mut recovered_data = BTreeMap::new();
    for (index, address) in seeds.iter().copied().enumerate() {
        let next = seeds.get(index + 1).copied();
        if let Some(decoded) = decode_function(
            &bytes,
            &sections,
            bitness,
            address,
            next,
            &imports_by_iat,
        ) {
            for data in &decoded.data {
                recovered_data
                    .entry(data.address)
                    .or_insert_with(|| data.clone());
            }
            decoded_by_address.insert(address, decoded);
        }
    }

    let mut function_symbols = Vec::new();
    for (address, decoded) in &decoded_by_address {
        let name = export_names
            .get(address)
            .cloned()
            .or_else(|| (*address == entry_point).then(|| "entry_point".to_owned()))
            .unwrap_or_else(|| default_function_name(*address, bitness));
        let end = decoded
            .file_offset
            .saturating_add(decoded.size)
            .min(bytes.len());
        let span = SourceSpan::binary(decoded.file_offset, end);
        let rva = address.saturating_sub(image_base);

        let mut locals = Vec::new();
        for local in &decoded.locals {
            let local_name = format!("local_{:X}", local.stack_offset.unsigned_abs());
            let local_end = local.file_offset.saturating_add(1).min(bytes.len());
            let local_symbol = Symbol::new(
                local_name.clone(),
                SymbolKind::LocalVariable,
                format!("{local_name}: {}", local.type_name),
                SourceSpan::binary(local.file_offset, local_end),
                None,
                Vec::new(),
            )
            .with_variable_type(TypeInfo::inferred(local.type_name.clone()));
            locals.push(local_symbol);
        }

        let symbol = Symbol::new(
            name.clone(),
            SymbolKind::Function,
            format!("unknown {name}(...)"),
            span,
            Some(span),
            locals,
        )
        .with_address(SymbolAddress::new(
            *address,
            rva,
            Some(decoded.file_offset as u64),
        ))
        .with_function_info(FunctionInfo {
            return_type: TypeInfo::unknown(),
            parameters: Vec::new(),
        });
        function_symbols.push(symbol);
    }

    let mut data_symbols = Vec::new();
    for data in recovered_data.values() {
        let name = default_data_name(data.address, bitness);
        let size = type_size(&data.type_name).max(1);
        let end = data.file_offset.saturating_add(size).min(bytes.len());
        let rva = data.address.saturating_sub(image_base);
        data_symbols.push(
            Symbol::new(
                name.clone(),
                SymbolKind::GlobalVariable,
                format!("{name}: {}", data.type_name),
                SourceSpan::binary(data.file_offset, end),
                None,
                Vec::new(),
            )
            .with_address(SymbolAddress::new(
                data.address,
                rva,
                Some(data.file_offset as u64),
            ))
            .with_variable_type(TypeInfo::inferred(data.type_name.clone())),
        );
    }

    // Imports are callable symbols too. They have no executable body in this
    // image, but making them first-class symbols lets callers ask "what calls
    // CreateFileW?" without loading the target DLL.
    let pointer_size = if bitness == 64 { 8 } else { 4 };
    let mut import_symbols = Vec::new();
    for import in &imports {
        let qualified_name = format!("{}!{}", import.library, import.name);
        let span = import
            .file_offset
            .and_then(|offset| usize::try_from(offset).ok())
            .map(|offset| SourceSpan::binary(offset, offset.saturating_add(pointer_size).min(bytes.len())))
            .unwrap_or_else(|| SourceSpan::binary(0, 0));
        import_symbols.push(
            Symbol::new(
                qualified_name.clone(),
                SymbolKind::ImportedFunction,
                format!("unknown {qualified_name}(...)"),
                span,
                None,
                Vec::new(),
            )
            .with_function_info(FunctionInfo {
                return_type: TypeInfo::unknown(),
                parameters: Vec::new(),
            }),
        );
    }

    let language = LanguageId::Custom(format!("pe-{}", architecture.label()));
    let mut outline = ModuleOutline::new(language);
    outline.imports = libraries.clone();
    outline.symbols = function_symbols;
    outline.symbols.extend(data_symbols);
    outline.symbols.extend(import_symbols);
    outline.rebuild_ids();

    let mut address_to_id = HashMap::<u64, SymbolId>::new();
    collect_address_ids(&outline.symbols, &mut address_to_id);
    let import_name_to_id = collect_import_ids(&outline.symbols);
    outline.dependencies = build_dependency_graph(
        &decoded_by_address,
        &address_to_id,
        &import_name_to_id,
        &libraries,
        bitness,
    );

    let mut functions = HashMap::new();
    for (address, decoded) in decoded_by_address {
        let Some(symbol_id) = address_to_id.get(&address).cloned() else {
            continue;
        };
        functions.insert(
            symbol_id.clone(),
            BinaryFunction {
                symbol_id,
                address,
                file_offset: decoded.file_offset,
                size: decoded.size,
                instructions: decoded.instructions,
                basic_blocks: decoded.basic_blocks,
            },
        );
    }

    let metadata = BinaryMetadata {
        format: BinaryFormat::Pe,
        architecture,
        image_base,
        entry_point,
        entry_rva,
        is_library,
        image_name,
        sections,
        imports,
        exports,
    };

    // `pe` borrows `bytes`; all retained information above is owned, so this
    // scope can end before the bytes are moved into BinaryDocument.
    drop(pe);
    Ok(BinaryDocument::assembled(bytes, outline, metadata, functions))
}

fn parse_sections(pe: &PE<'_>, image_base: u64) -> Vec<BinarySection> {
    pe.sections
        .iter()
        .map(|section| {
            let name = section.name().unwrap_or("<unnamed>").to_owned();
            let rva = section.virtual_address as u64;
            BinarySection {
                name,
                virtual_address: image_base.saturating_add(rva),
                rva,
                virtual_size: section.virtual_size as u64,
                file_offset: section.pointer_to_raw_data as u64,
                file_size: section.size_of_raw_data as u64,
                readable: section.characteristics & IMAGE_SCN_MEM_READ != 0,
                writable: section.characteristics & IMAGE_SCN_MEM_WRITE != 0,
                executable: section.characteristics & IMAGE_SCN_MEM_EXECUTE != 0,
            }
        })
        .collect()
}

fn parse_imports(pe: &PE<'_>, image_base: u64) -> Vec<BinaryImport> {
    pe.imports
        .iter()
        .map(|import| {
            let rva = import.rva as u64;
            BinaryImport {
                library: import.dll.to_owned(),
                name: import.name.to_string(),
                ordinal: import.ordinal,
                iat_address: image_base.saturating_add(rva),
                iat_rva: rva,
                file_offset: Some(import.offset as u64),
            }
        })
        .collect()
}

fn parse_exports(pe: &PE<'_>, image_base: u64) -> Vec<BinaryExport> {
    pe.exports
        .iter()
        .map(|export| {
            let rva = export.rva as u64;
            let address = image_base.saturating_add(rva);
            BinaryExport {
                name: export
                    .name
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("export_{rva:08X}")),
                address,
                rva,
                file_offset: export.offset.map(|offset| offset as u64),
                size: export.size as u64,
            }
        })
        .collect()
}

fn build_dependency_graph(
    functions: &BTreeMap<u64, DecodedFunction>,
    address_to_id: &HashMap<u64, SymbolId>,
    import_name_to_id: &HashMap<String, SymbolId>,
    libraries: &[String],
    bitness: u32,
) -> DependencyGraph {
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct EdgeKey {
        from: SymbolId,
        target: DependencyTarget,
        kind: crate::DependencyKind,
        dispatch: DispatchKind,
        resolution: Resolution,
        candidates: Vec<SymbolId>,
    }

    let mut counts: HashMap<EdgeKey, usize> = HashMap::new();
    for (function_address, function) in functions {
        let Some(from) = address_to_id.get(function_address).cloned() else {
            continue;
        };
        for dependency in &function.dependencies {
            let (target, resolution, candidates) = match &dependency.target {
                PendingTarget::Address(address) => match address_to_id.get(address) {
                    Some(id) => (
                        DependencyTarget::Symbol(id.clone()),
                        Resolution::Exact,
                        Vec::new(),
                    ),
                    None => (
                        DependencyTarget::Name(default_function_name(*address, bitness)),
                        dependency.resolution,
                        Vec::new(),
                    ),
                },
                PendingTarget::Import(name) => (
                    DependencyTarget::Name(name.clone()),
                    dependency.resolution,
                    import_name_to_id
                        .get(&name.to_ascii_lowercase())
                        .cloned()
                        .into_iter()
                        .collect(),
                ),
                PendingTarget::Name(name) => (
                    DependencyTarget::Name(name.clone()),
                    dependency.resolution,
                    Vec::new(),
                ),
                PendingTarget::Data(address) => match address_to_id.get(address) {
                    Some(id) => (
                        DependencyTarget::Symbol(id.clone()),
                        Resolution::Probable,
                        Vec::new(),
                    ),
                    None => (
                        DependencyTarget::Name(default_data_name(*address, bitness)),
                        Resolution::Unresolved,
                        Vec::new(),
                    ),
                },
            };
            let key = EdgeKey {
                from: from.clone(),
                target,
                kind: dependency.kind,
                dispatch: dependency.dispatch,
                resolution,
                candidates,
            };
            *counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut edges: Vec<DependencyEdge> = counts
        .into_iter()
        .map(|(key, occurrences)| DependencyEdge {
            from: key.from,
            target: key.target,
            kind: key.kind,
            dispatch: key.dispatch,
            resolution: key.resolution,
            candidates: key.candidates,
            type_arguments: Vec::new(),
            occurrences,
            origin: DependencyOrigin::Parser,
        })
        .collect();
    edges.sort_by(|left, right| {
        left.from
            .as_str()
            .cmp(right.from.as_str())
            .then_with(|| format!("{:?}", left.target).cmp(&format!("{:?}", right.target)))
    });

    let mut seen = HashSet::new();
    let imports = libraries
        .iter()
        .filter(|library| seen.insert(library.to_ascii_lowercase()))
        .map(|library| ImportDependency {
            target: library.clone(),
            raw: library.clone(),
        })
        .collect();

    DependencyGraph { edges, imports }
}


fn collect_import_ids(symbols: &[Symbol]) -> HashMap<String, SymbolId> {
    fn collect(symbols: &[Symbol], out: &mut HashMap<String, SymbolId>) {
        for symbol in symbols {
            if symbol.kind == SymbolKind::ImportedFunction {
                out.insert(symbol.name.to_ascii_lowercase(), symbol.id.clone());
            }
            collect(&symbol.children, out);
        }
    }

    let mut out = HashMap::new();
    collect(symbols, &mut out);
    out
}

fn collect_address_ids(symbols: &[Symbol], out: &mut HashMap<u64, SymbolId>) {
    for symbol in symbols {
        if let Some(address) = symbol.address {
            out.insert(address.virtual_address, symbol.id.clone());
        }
        collect_address_ids(&symbol.children, out);
    }
}

fn default_function_name(address: u64, bitness: u32) -> String {
    if bitness == 64 {
        format!("sub_{address:016X}")
    } else {
        format!("sub_{address:08X}")
    }
}

fn default_data_name(address: u64, bitness: u32) -> String {
    if bitness == 64 {
        format!("global_{address:016X}")
    } else {
        format!("global_{address:08X}")
    }
}

fn type_size(name: &str) -> usize {
    match name {
        "u8" => 1,
        "u16" => 2,
        "u32" => 4,
        "u64" => 8,
        "u128" => 16,
        _ => 1,
    }
}

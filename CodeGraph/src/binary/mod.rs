//! Binary-analysis support using the same symbol/dependency model as source files.
//!
//! The first built-in backend handles PE32/PE32+ x86 and x86-64 images. Binary
//! analysis is intentionally lightweight: it recovers useful navigation data
//! (functions, calls/callers, imports, data references and simple stack locals)
//! without pretending to be a full decompiler.

mod pe;
mod x86;

use crate::{DependencyEdge, ModuleOutline, Result, Symbol, SymbolId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// Binary container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryFormat {
    Pe,
}

/// CPU architecture used by the binary backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryArchitecture {
    X86,
    X86_64,
    Unknown(u16),
}

impl BinaryArchitecture {
    pub fn bitness(self) -> Option<u32> {
        match self {
            Self::X86 => Some(32),
            Self::X86_64 => Some(64),
            Self::Unknown(_) => None,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::X86 => "x86".into(),
            Self::X86_64 => "x86-64".into(),
            Self::Unknown(machine) => format!("unknown-0x{machine:04X}"),
        }
    }
}

/// One PE section with the address/file mapping needed by analysis tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinarySection {
    pub name: String,
    pub virtual_address: u64,
    pub rva: u64,
    pub virtual_size: u64,
    pub file_offset: u64,
    pub file_size: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
}

impl BinarySection {
    pub fn contains_va(&self, address: u64) -> bool {
        let size = self.virtual_size.max(self.file_size);
        address >= self.virtual_address && address < self.virtual_address.saturating_add(size)
    }
}

/// Imported function or data symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryImport {
    pub library: String,
    pub name: String,
    pub ordinal: u16,
    /// Address of the import address table slot.
    pub iat_address: u64,
    pub iat_rva: u64,
    pub file_offset: Option<u64>,
}

/// Exported symbol from the current image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryExport {
    pub name: String,
    pub address: u64,
    pub rva: u64,
    pub file_offset: Option<u64>,
    pub size: u64,
}

/// Basic image metadata shown without loading disassembly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryMetadata {
    pub format: BinaryFormat,
    pub architecture: BinaryArchitecture,
    pub image_base: u64,
    pub entry_point: u64,
    pub entry_rva: u64,
    pub is_library: bool,
    pub image_name: Option<String>,
    pub sections: Vec<BinarySection>,
    pub imports: Vec<BinaryImport>,
    pub exports: Vec<BinaryExport>,
}

/// One decoded instruction. The text is formatted once and retained so callers
/// can selectively expose a function without retaining iced-x86 objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryInstruction {
    pub address: u64,
    pub file_offset: usize,
    pub bytes: Vec<u8>,
    pub text: String,
}

/// Lightweight basic block recovered from control-flow boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryBasicBlock {
    pub start_address: u64,
    pub end_address: u64,
}

/// Binary-only information attached to a CodeGraph function symbol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryFunction {
    pub symbol_id: SymbolId,
    pub address: u64,
    pub file_offset: usize,
    pub size: usize,
    pub instructions: Vec<BinaryInstruction>,
    pub basic_blocks: Vec<BinaryBasicBlock>,
}

/// Parsed executable/library. The compact [`ModuleOutline`] is the same graph
/// representation used by source files; raw bytes and disassembly stay private
/// until explicitly requested.
pub struct BinaryDocument {
    bytes: Vec<u8>,
    outline: ModuleOutline,
    metadata: BinaryMetadata,
    functions: HashMap<SymbolId, BinaryFunction>,
}

impl BinaryDocument {
    /// Parse a supported executable image from bytes.
    ///
    /// Format detection is intentionally tiny for now: PE files begin with the
    /// DOS `MZ` signature. Future ELF/Mach-O backends can be added here without
    /// changing the document API used by callers.
    pub fn parse(bytes: Vec<u8>) -> Result<Self> {
        if bytes.starts_with(b"MZ") {
            return Self::parse_pe(bytes);
        }
        Err(crate::Error::BinaryParse(
            "unsupported binary format (currently PE EXE/DLL only)".into(),
        ))
    }

    /// Parse a PE32/PE32+ image and perform lightweight x86/x64 analysis.
    pub fn parse_pe(bytes: Vec<u8>) -> Result<Self> {
        pe::parse_pe(bytes)
    }

    /// Parse a supported binary from disk. Currently `.exe` and `.dll` are PE.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|error| crate::Error::Io {
            path: path.display().to_string(),
            message: error.to_string(),
        })?;
        Self::parse(bytes)
    }

    pub fn is_supported_path(path: impl AsRef<Path>) -> bool {
        matches!(
            path.as_ref()
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| value.to_ascii_lowercase())
                .as_deref(),
            Some("exe") | Some("dll")
        )
    }

    pub fn outline(&self) -> &ModuleOutline {
        &self.outline
    }

    pub fn metadata(&self) -> &BinaryMetadata {
        &self.metadata
    }

    pub fn dependencies_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.dependencies_of(id)
    }

    pub fn dependents_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.dependents_of(id)
    }

    pub fn calls_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.calls_of(id)
    }

    pub fn callers_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        self.outline.dependencies.callers_of(id)
    }

    pub fn function(&self, id: &SymbolId) -> Option<&BinaryFunction> {
        self.functions.get(id)
    }

    pub fn disassembly_of(&self, id: &SymbolId) -> Option<&[BinaryInstruction]> {
        Some(&self.functions.get(id)?.instructions)
    }

    pub fn basic_blocks_of(&self, id: &SymbolId) -> Option<&[BinaryBasicBlock]> {
        Some(&self.functions.get(id)?.basic_blocks)
    }

    pub fn symbol_at_address(&self, address: u64) -> Option<&Symbol> {
        fn find(symbols: &[Symbol], address: u64) -> Option<&Symbol> {
            for symbol in symbols {
                if symbol.address.map(|location| location.virtual_address) == Some(address) {
                    return Some(symbol);
                }
                if let Some(found) = find(&symbol.children, address) {
                    return Some(found);
                }
            }
            None
        }
        find(&self.outline.symbols, address)
    }

    /// Deliberately expose the file bytes backing one recovered symbol.
    pub fn bytes_of(&self, id: &SymbolId) -> Result<&[u8]> {
        let symbol = self
            .outline
            .find(id)
            .ok_or_else(|| crate::Error::SymbolNotFound(id.to_string()))?;
        let span = symbol.span;
        if span.start_byte > span.end_byte || span.end_byte > self.bytes.len() {
            return Err(crate::Error::InvalidSourceRange);
        }
        Ok(&self.bytes[span.start_byte..span.end_byte])
    }

    pub(crate) fn assembled(
        bytes: Vec<u8>,
        outline: ModuleOutline,
        metadata: BinaryMetadata,
        functions: HashMap<SymbolId, BinaryFunction>,
    ) -> Self {
        Self {
            bytes,
            outline,
            metadata,
            functions,
        }
    }
}

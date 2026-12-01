//! Read-only analysis of PE32+ (x86-64) images.
//!
//! The console's CPU is x86-64, so a title executable is an ordinary PE32+
//! image. This crate only *reads* it: it extracts sections and the import
//! table (which DLLs and functions the title calls) so we know exactly what
//! the runtime must provide. It never modifies anything.

use object::LittleEndian as LE;
use object::pe::ImageNtHeaders64;
use object::read::pe::{
    ImageNtHeaders, ImageOptionalHeader, Import, ImportTable, PeFile64,
};

/// `IMAGE_FILE_MACHINE_AMD64`.
pub const MACHINE_AMD64: u16 = 0x8664;

/// Everything we need from a PE32+ image, extracted in one pass.
#[derive(Debug)]
pub struct Image {
    pub machine: u16,
    pub subsystem: u16,
    pub image_base: u64,
    pub size_of_image: u32,
    pub entry_rva: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub sections: Vec<Section>,
    pub imports: Vec<ImportModule>,
    pub tls: Option<TlsInfo>,
}

#[derive(Debug)]
pub struct Section {
    pub name: String,
    pub rva: u32,
    pub virtual_size: u32,
    pub file_offset: u32,
    pub file_size: u32,
    pub characteristics: u32,
}

/// One imported DLL and the functions taken from it.
#[derive(Debug)]
pub struct ImportModule {
    /// DLL name exactly as written in the image (case preserved).
    pub dll: String,
    pub entries: Vec<ImportEntry>,
}

#[derive(Debug)]
pub struct ImportEntry {
    /// Symbol name, or `#ordinal` for ordinal-only imports.
    pub symbol: String,
    /// RVA of the 8-byte IAT slot the loader must fill in.
    pub iat_slot_rva: u32,
}

/// The image's TLS callbacks, in call order.
#[derive(Debug)]
pub struct TlsInfo {
    pub directory_rva: u32,
    pub callback_rvas: Vec<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum PeError {
    #[error("unsupported image: {0}")]
    Unsupported(String),
    #[error("malformed image: {0}")]
    Malformed(String),
}

impl From<object::read::Error> for PeError {
    fn from(e: object::read::Error) -> Self {
        PeError::Malformed(e.to_string())
    }
}

impl Image {
    pub fn parse(data: &[u8]) -> Result<Self, PeError> {
        let kind = object::FileKind::parse(data)?;
        if kind != object::FileKind::Pe64 {
            return Err(PeError::Unsupported(format!(
                "expected PE32+, found {kind:?}"
            )));
        }

        let file = PeFile64::parse(data)?;
        let nt = file.nt_headers();
        let fh = nt.file_header();
        let opt = nt.optional_header();

        let machine = fh.machine.get(LE).0;
        if machine != MACHINE_AMD64 {
            return Err(PeError::Unsupported(format!(
                "machine 0x{machine:04x} is not AMD64"
            )));
        }

        let sections: Vec<Section> = file
            .section_table()
            .iter()
            .map(|s| Section {
                name: String::from_utf8_lossy(s.raw_name()).into_owned(),
                rva: s.virtual_address.get(LE),
                virtual_size: s.virtual_size.get(LE),
                file_offset: s.pointer_to_raw_data.get(LE),
                file_size: s.size_of_raw_data.get(LE),
                characteristics: s.characteristics.get(LE).0,
            })
            .collect();

        // Validate raw-data bounds before accepting the image.
        for section in &sections {
            if section.file_size == 0 {
                continue;
            }
            let start = u64::from(section.file_offset);
            let size = u64::from(section.file_size);
            let end = start
                .checked_add(size)
                .ok_or_else(|| PeError::Malformed(format!(
                    "section '{}' has invalid raw-data bounds",
                    section.name
                )))?;
            if end > data.len() as u64 {
                return Err(PeError::Malformed(format!(
                    "section '{}' extends beyond file bounds",
                    section.name
                )));
            }
        }

        let imports = match file.import_table()? {
            Some(table) => parse_imports(&table, opt.size_of_image())?,
            None => Vec::new(),
        };
        let tls = parse_tls(&file, data, opt.image_base(), &sections)?;

        Ok(Image {
            machine,
            subsystem: opt.subsystem().0,
            image_base: opt.image_base(),
            size_of_image: opt.size_of_image(),
            entry_rva: opt.address_of_entry_point(),
            stack_reserve: opt.size_of_stack_reserve(),
            stack_commit: opt.size_of_stack_commit(),
            sections,
            imports,
            tls,
        })
    }

    pub fn import_count(&self) -> usize {
        self.imports.iter().map(|m| m.entries.len()).sum()
    }
}

fn rva_to_file_offset(sections: &[Section], rva: u32) -> Option<usize> {
    sections.iter().find_map(|s| {
        let delta = rva.checked_sub(s.rva)?;
        let backed = if s.virtual_size == 0 {
            s.file_size
        } else {
            s.virtual_size.min(s.file_size)
        };
        (delta < backed).then(|| (s.file_offset + delta) as usize)
    })
}

fn read_u64(data: &[u8], off: usize) -> Result<u64, PeError> {
    data.get(off..off + 8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| PeError::Malformed("truncated TLS data".into()))
}

fn parse_tls(
    file: &PeFile64<'_>,
    data: &[u8],
    image_base: u64,
    sections: &[Section],
) -> Result<Option<TlsInfo>, PeError> {
    const DIR_TLS: usize = 9;
    const TLS_ADDRESS_OF_CALLBACKS: u32 = 24;

    let Some(dd) = file.data_directory(DIR_TLS) else {
        return Ok(None);
    };
    let directory_rva = dd.virtual_address.get(LE);
    if directory_rva == 0 {
        return Ok(None);
    }

    let off = rva_to_file_offset(sections, directory_rva + TLS_ADDRESS_OF_CALLBACKS)
        .ok_or_else(|| PeError::Malformed("TLS directory outside sections".into()))?;
    let callbacks_va = read_u64(data, off)?;

    let mut callback_rvas = Vec::new();
    if callbacks_va != 0 {
        let array_rva = callbacks_va
            .checked_sub(image_base)
            .and_then(|r| u32::try_from(r).ok())
            .ok_or_else(|| {
                PeError::Malformed(format!("TLS callback VA {callbacks_va:#x} outside image"))
            })?;
        let mut off = rva_to_file_offset(sections, array_rva)
            .ok_or_else(|| PeError::Malformed("TLS callback array outside sections".into()))?;
        for _ in 0..1024 {
            let va = read_u64(data, off)?;
            if va == 0 {
                break;
            }
            let rva = va
                .checked_sub(image_base)
                .and_then(|r| u32::try_from(r).ok())
                .ok_or_else(|| {
                    PeError::Malformed(format!("TLS callback VA {va:#x} outside image"))
                })?;
            callback_rvas.push(rva);
            off += 8;
        }
    }

    Ok(Some(TlsInfo {
        directory_rva,
        callback_rvas,
    }))
}

fn parse_imports(
    table: &ImportTable<'_>,
    size_of_image: u32,
) -> Result<Vec<ImportModule>, PeError> {
    let mut modules = Vec::new();
    let mut descriptors = table.descriptors()?;
    while let Some(desc) = descriptors.next()? {
        let iat_rva = desc.first_thunk.get(LE);
        // Prefer the unbound name table; fall back to the IAT for old linkers.
        let int_rva = match desc.original_first_thunk.get(LE) {
            0 => iat_rva,
            rva => rva,
        };
        let dll = String::from_utf8_lossy(table.name(desc.name.get(LE))?).into_owned();

        let mut entries = Vec::new();
        let mut thunks = table.thunks(int_rva)?;
        while let Some(thunk) = thunks.next::<ImageNtHeaders64>()? {
            let iat_slot_rva = u32::try_from(entries.len() * 8)
                .ok()
                .and_then(|offset| iat_rva.checked_add(offset))
                .filter(|&rva| rva.checked_add(8).is_some_and(|end| end <= size_of_image))
                .ok_or_else(|| {
                    PeError::Malformed(format!("IAT at {iat_rva:#x} runs outside the image"))
                })?;
            let symbol = match table.import::<ImageNtHeaders64>(thunk)? {
                Import::Ordinal(o) => format!("#{o}"),
                Import::Name(_hint, name) => String::from_utf8_lossy(name).into_owned(),
            };
            entries.push(ImportEntry {
                symbol,
                iat_slot_rva,
            });
        }

        modules.push(ImportModule { dll, entries });
    }
    Ok(modules)
}

//! Bounded decoding with offsets in the original file, shared by text consumers.
use std::{
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    ops::Range,
    sync::OnceLock,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SAMPLE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1251,
    Koi8R,
    Cp866,
}

/// Encode incrementally; never silently replace characters that cannot round-trip.
pub(crate) struct Writer<W> {
    output: W,
    format: Format,
}

impl<W: Write> Writer<W> {
    pub fn new(mut output: W, format: Format) -> io::Result<Self> {
        if format.bom != 0 {
            output.write_all(match format.encoding {
                Encoding::Utf8 => b"\xef\xbb\xbf",
                Encoding::Utf16Le => b"\xff\xfe",
                Encoding::Utf16Be => b"\xfe\xff",
                _ => return Err(io::Error::other("Unsupported byte-order mark")),
            })?;
        }
        Ok(Self { output, format })
    }

    pub fn write_text(&mut self, text: &str) -> io::Result<()> {
        match self.format.encoding {
            Encoding::Utf8 => self.output.write_all(text.as_bytes()),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                for unit in text.encode_utf16() {
                    let bytes = if self.format.encoding == Encoding::Utf16Le {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    };
                    self.output.write_all(&bytes)?;
                }
                Ok(())
            }
            encoding => {
                let codec = match encoding {
                    Encoding::Windows1251 => encoding_rs::WINDOWS_1251,
                    Encoding::Koi8R => encoding_rs::KOI8_R,
                    _ => encoding_rs::IBM866,
                };
                let (encoded, _, errors) = codec.encode(text);
                if errors {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Text contains characters not representable in {}",
                            self.format.name()
                        ),
                    ));
                }
                self.output.write_all(&encoded)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Format {
    pub encoding: Encoding,
    pub bom: u8,
    pub uncertain: bool,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self.encoding {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Windows1251 => "Windows-1251",
            Encoding::Koi8R => "KOI8-R",
            Encoding::Cp866 => "CP866",
        }
    }

    pub fn byte_compatible(self) -> bool {
        self.encoding == Encoding::Utf8 && self.bom == 0 && !self.uncertain
    }

    pub fn detect(sample: &[u8], eof: bool) -> Self {
        let marked = if sample.starts_with(b"\xef\xbb\xbf") {
            Some((Encoding::Utf8, 3))
        } else if sample.starts_with(b"\xff\xfe\0\0") || sample.starts_with(b"\0\0\xfe\xff") {
            return Self {
                uncertain: true,
                ..Self::default()
            };
        } else if sample.starts_with(b"\xff\xfe") {
            Some((Encoding::Utf16Le, 2))
        } else if sample.starts_with(b"\xfe\xff") {
            Some((Encoding::Utf16Be, 2))
        } else {
            None
        };
        if let Some((encoding, bom)) = marked {
            return Self {
                encoding,
                bom,
                uncertain: false,
            };
        }
        if std::str::from_utf8(sample).is_ok()
            || (!eof && std::str::from_utf8(sample).is_err_and(|e| e.error_len().is_none()))
        {
            return Self::default();
        }
        let (label, confidence, _) = chardet::detect(sample);
        let encoding = match label.to_ascii_lowercase().as_str() {
            "windows-1251" => Some(Encoding::Windows1251),
            "koi8-r" => Some(Encoding::Koi8R),
            "ibm866" | "cp866" => Some(Encoding::Cp866),
            _ => None,
        };
        match encoding.filter(|_| confidence >= 0.80) {
            Some(encoding) => Self {
                encoding,
                bom: 0,
                uncertain: false,
            },
            None => Self {
                uncertain: true,
                ..Self::default()
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct Character {
    pub ch: char,
    pub bytes: Range<u64>,
}

pub(crate) struct Reader<R> {
    reader: BufReader<R>,
    format: Format,
    position: u64,
    replaced: bool,
    binary: bool,
}

impl<R: Read + Seek> Reader<R> {
    pub fn new(mut input: R, forced: Option<Format>) -> io::Result<Self> {
        let mut sample = vec![0; SAMPLE];
        let mut count = 0;
        while count < sample.len() {
            let n = input.read(&mut sample[count..])?;
            if n == 0 {
                break;
            }
            count += n;
        }
        sample.truncate(count);
        let format = forced.unwrap_or_else(|| Format::detect(&sample, count < SAMPLE));
        let binary = !matches!(format.encoding, Encoding::Utf16Le | Encoding::Utf16Be)
            && sample.contains(&0);
        input.seek(SeekFrom::Start(format.bom as u64))?;
        Ok(Self {
            reader: BufReader::with_capacity(SAMPLE, input),
            format,
            position: format.bom as u64,
            replaced: false,
            binary,
        })
    }

    pub fn get_ref(&self) -> &R {
        self.reader.get_ref()
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn has_replacements(&self) -> bool {
        self.replaced
    }

    pub fn is_binary(&self) -> bool {
        self.binary
    }

    pub fn seek(&mut self, offset: u64) -> io::Result<()> {
        self.position = offset.max(self.format.bom as u64);
        self.reader.seek(SeekFrom::Start(self.position))?;
        Ok(())
    }

    fn byte(&mut self) -> io::Result<Option<u8>> {
        let byte = self.reader.fill_buf()?.first().copied();
        if byte.is_some() {
            self.reader.consume(1);
            self.position += 1;
        }
        Ok(byte)
    }

    fn replacement(&mut self) -> char {
        self.replaced = true;
        '\u{fffd}'
    }

    fn unit(&mut self, first: u8) -> io::Result<Option<u16>> {
        Ok(self.byte()?.map(|second| match self.format.encoding {
            Encoding::Utf16Le => u16::from_le_bytes([first, second]),
            _ => u16::from_be_bytes([first, second]),
        }))
    }

    pub fn next(&mut self) -> io::Result<Option<Character>> {
        let start = self.position;
        let Some(first) = self.byte()? else {
            return Ok(None);
        };
        let ch = match self.format.encoding {
            Encoding::Utf8 if first < 0x80 => char::from(first),
            Encoding::Utf8 => {
                let count = match first {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                let mut bytes = [first, 0, 0, 0];
                let mut len = 1;
                while len < count {
                    let Some(&next) = self.reader.fill_buf()?.first() else {
                        break;
                    };
                    if !(0x80..=0xbf).contains(&next)
                        || (len == 1
                            && ((first == 0xe0 && next < 0xa0)
                                || (first == 0xed && next >= 0xa0)
                                || (first == 0xf0 && next < 0x90)
                                || (first == 0xf4 && next >= 0x90)))
                    {
                        break;
                    }
                    bytes[len] = self.byte()?.unwrap_or_default();
                    len += 1;
                }
                match std::str::from_utf8(&bytes[..len])
                    .ok()
                    .and_then(|s| s.chars().next())
                {
                    Some(ch) => ch,
                    None => self.replacement(),
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => match self.unit(first)? {
                None => self.replacement(),
                Some(high @ 0xd800..=0xdbff) => {
                    let after_high = self.position;
                    let low = match self.byte()? {
                        Some(first) => self.unit(first)?,
                        None => None,
                    };
                    if let Some(low @ 0xdc00..=0xdfff) = low {
                        char::from_u32(
                            0x10000 + ((high as u32 - 0xd800) << 10) + low as u32 - 0xdc00,
                        )
                        .unwrap_or('\u{fffd}')
                    } else {
                        self.seek(after_high)?;
                        self.replacement()
                    }
                }
                Some(0xdc00..=0xdfff) => self.replacement(),
                Some(unit) => char::from_u32(unit as u32).unwrap_or('\u{fffd}'),
            },
            encoding => {
                let ch = single_byte(encoding, first);
                if ch == '\u{fffd}' {
                    self.replaced = true;
                }
                ch
            }
        };
        Ok(Some(Character {
            ch,
            bytes: start..self.position,
        }))
    }

    pub fn line(&mut self, line: &mut Line, limit: usize) -> io::Result<bool> {
        line.clear(self.position);
        while let Some(ch) = self.next()? {
            if line.text.len() + ch.ch.len_utf8() > limit {
                return Err(io::Error::other(
                    "Decoded line exceeds display budget; showing plain text",
                ));
            }
            let newline = ch.ch == '\n';
            line.push(ch);
            if newline {
                break;
            }
        }
        Ok(!line.text.is_empty())
    }
}

fn single_byte(encoding: Encoding, byte: u8) -> char {
    static WINDOWS: OnceLock<[char; 256]> = OnceLock::new();
    static KOI: OnceLock<[char; 256]> = OnceLock::new();
    static DOS: OnceLock<[char; 256]> = OnceLock::new();
    let (table, codec) = match encoding {
        Encoding::Windows1251 => (&WINDOWS, encoding_rs::WINDOWS_1251),
        Encoding::Koi8R => (&KOI, encoding_rs::KOI8_R),
        _ => (&DOS, encoding_rs::IBM866),
    };
    table.get_or_init(|| {
        std::array::from_fn(|byte| {
            let bytes = [byte as u8];
            codec
                .decode_without_bom_handling(&bytes)
                .0
                .chars()
                .next()
                .unwrap_or('\u{fffd}')
        })
    })[byte as usize]
}

#[derive(Default)]
pub(crate) struct Line {
    text: String,
    boundaries: Vec<(usize, u64)>,
}

impl Line {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn clear(&mut self, offset: u64) {
        self.text.clear();
        self.boundaries.clear();
        self.boundaries.push((0, offset));
    }
    pub fn push(&mut self, ch: Character) {
        if self.boundaries.is_empty() {
            self.boundaries.push((0, ch.bytes.start));
        }
        self.text.push(ch.ch);
        self.boundaries.push((self.text.len(), ch.bytes.end));
    }
    pub fn pop(&mut self) {
        self.text.pop();
        self.boundaries.pop();
    }
    pub fn source(&self, range: Range<usize>) -> Range<u64> {
        let at = |offset| self.boundaries[self.boundaries.partition_point(|&(i, _)| i < offset)].1;
        at(range.start)..at(range.end)
    }
}

pub(crate) fn cell_width(grapheme: &str, column: u64) -> u64 {
    if grapheme == "\t" {
        4 - column % 4
    } else if grapheme == "\n" {
        0
    } else if grapheme.chars().any(char::is_control) {
        1
    } else {
        grapheme.width() as u64
    }
}

pub(crate) fn columns(text: &str) -> u64 {
    text.graphemes(true)
        .fold(0, |column, g| column + cell_width(g, column))
}

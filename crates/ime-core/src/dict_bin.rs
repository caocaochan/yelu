//! Fast compact binary dictionary format (`.imedict`) for loading 100K–300K+
//! Simplified Chinese phrases, English words, and N-gram transitions in milliseconds.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::lm::StaticNgramLm;
use crate::trie::{EnglishTrie, PinyinLexicon};

const MAGIC: &[u8; 8] = b"IMEDICT1";

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "dict token too long"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(bytes)
}

fn read_str<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len_buf = [0u8; 2];
    r.read_exact(&mut len_buf)?;
    let len = u16::from_le_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_f32<R: Read>(r: &mut R) -> io::Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}

#[derive(Debug, Clone, Copy)]
pub struct BinaryDictStats {
    pub zh_entries: usize,
    pub en_words: usize,
    pub bigrams: usize,
    pub trigrams: usize,
}

/// Serialize the combined ZH Pinyin lexicon, English trie, and N-gram LM to `.imedict`.
pub fn save_binary_dict(
    path: &Path,
    zh: &PinyinLexicon,
    en: &EnglishTrie,
    lm: &StaticNgramLm,
) -> io::Result<BinaryDictStats> {
    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    w.write_all(MAGIC)?;

    // Section 1: Chinese Pinyin entries
    let zh_count = zh.entry_count() as u32;
    w.write_all(&zh_count.to_le_bytes())?;
    for (py, entries) in zh.iter_exact() {
        for e in entries {
            write_str(&mut w, py)?;
            write_str(&mut w, &e.text)?;
            w.write_all(&e.log_prob.to_le_bytes())?;
        }
    }

    // Section 2: English words
    let en_count = en.word_count() as u32;
    w.write_all(&en_count.to_le_bytes())?;
    for e in en.iter_words() {
        write_str(&mut w, &e.text)?;
        w.write_all(&e.log_prob.to_le_bytes())?;
    }

    // Section 3: Bigrams
    let bg_count = lm.bigram_count() as u32;
    w.write_all(&bg_count.to_le_bytes())?;
    for ((w1, w2), lp) in lm.iter_bigrams() {
        write_str(&mut w, w1)?;
        write_str(&mut w, w2)?;
        w.write_all(&lp.to_le_bytes())?;
    }

    // Section 4: Trigrams
    let tg_count = lm.trigram_count() as u32;
    w.write_all(&tg_count.to_le_bytes())?;
    for ((w1, w2, w3), lp) in lm.iter_trigrams() {
        write_str(&mut w, w1)?;
        write_str(&mut w, w2)?;
        write_str(&mut w, w3)?;
        w.write_all(&lp.to_le_bytes())?;
    }

    w.flush()?;
    Ok(BinaryDictStats {
        zh_entries: zh_count as usize,
        en_words: en_count as usize,
        bigrams: bg_count as usize,
        trigrams: tg_count as usize,
    })
}

/// Load a `.imedict` binary dictionary into the provided lexicons and N-gram LM.
pub fn load_binary_dict(
    path: &Path,
    zh: &mut PinyinLexicon,
    en: &mut EnglishTrie,
    lm: &mut StaticNgramLm,
) -> io::Result<BinaryDictStats> {
    let file = File::open(path)?;
    let mut r = BufReader::with_capacity(256 * 1024, file);

    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid .imedict file magic header",
        ));
    }

    let zh_count = read_u32(&mut r)? as usize;
    zh.reserve_bulk(zh_count);
    for _ in 0..zh_count {
        let py = read_str(&mut r)?;
        let word = read_str(&mut r)?;
        let lp = read_f32(&mut r)?;
        zh.insert_bulk(&py, word, lp);
    }
    zh.finalize_bulk();

    let en_count = read_u32(&mut r)? as usize;
    for _ in 0..en_count {
        let word = read_str(&mut r)?;
        let lp = read_f32(&mut r)?;
        en.insert(word, lp);
    }

    let bg_count = read_u32(&mut r)? as usize;
    lm.reserve_bulk(bg_count, 0);
    for _ in 0..bg_count {
        let w1 = read_str(&mut r)?;
        let w2 = read_str(&mut r)?;
        let lp = read_f32(&mut r)?;
        lm.insert_bigram_bulk(w1, w2, lp);
    }

    let tg_count = read_u32(&mut r)? as usize;
    lm.reserve_bulk(0, tg_count);
    for _ in 0..tg_count {
        let w1 = read_str(&mut r)?;
        let w2 = read_str(&mut r)?;
        let w3 = read_str(&mut r)?;
        let lp = read_f32(&mut r)?;
        lm.insert_trigram_bulk(w1, w2, w3, lp);
    }
    lm.finalize_bulk();

    Ok(BinaryDictStats {
        zh_entries: zh_count,
        en_words: en_count,
        bigrams: bg_count,
        trigrams: tg_count,
    })
}

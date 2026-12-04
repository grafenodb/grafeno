//! Full-text index: a tokenizer and BM25 ranking over redb tables.
//!
//! The index is updated inside the same write transaction as the graph, so a
//! node and its indexed text are always consistent.

use std::collections::HashMap;

use grafeno_core::{NodeId, Result};
use redb::{ReadableTable, TableHandle, WriteTransaction};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::Hit;
use crate::compress::Packer;
use crate::store::{
    POSTINGS, PostingKey, RecordKey, TEXT_LENGTHS, TEXT_STATS, TEXT_VALUES, TEXTS, storage,
};

const MAX_TERM_CHARS: usize = 64;
const K1: f32 = 1.2;
const B: f32 = 0.75;

/// Common English and Spanish words, without accents (terms are compared
/// after removing them).
const STOPWORDS: &[&str] = &[
    // English
    "an", "and", "are", "as", "at", "be", "but", "by", "for", "from", "has", "have", "he", "her",
    "his", "if", "in", "into", "is", "it", "its", "of", "on", "or", "our", "she", "so", "than",
    "that", "the", "their", "them", "then", "there", "these", "they", "this", "to", "was", "we",
    "were", "what", "when", "where", "which", "who", "will", "with", "you", "your",
    // Spanish
    "al", "algo", "como", "con", "de", "del", "el", "ella", "ellos", "en", "entre", "era", "es",
    "esa", "ese", "eso", "esta", "este", "esto", "fue", "ha", "han", "hay", "la", "las", "le",
    "les", "lo", "los", "mas", "me", "mi", "muy", "no", "nos", "para", "pero", "por", "que", "se",
    "si", "sin", "sobre", "son", "su", "sus", "te", "tu", "un", "una", "uno", "unos", "unas", "ya",
    "yo",
];

/// The language a namespace's node texts are written in: their words are
/// reduced to their stem ("decisiones", "decisión" → "decision"), in the
/// index and in the questions. Without one, words are kept whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Language {
    #[serde(rename = "en")]
    English,
    #[serde(rename = "es")]
    Spanish,
}

impl Language {
    /// `en` or `english`, `es` or `spanish` (any case).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Some(Language::English),
            "es" | "spanish" | "espanol" | "español" => Some(Language::Spanish),
            _ => None,
        }
    }

    /// Its code: `en` or `es`.
    pub fn code(self) -> &'static str {
        match self {
            Language::English => "en",
            Language::Spanish => "es",
        }
    }
}

/// English words common enough to tell the language of a text by.
const ENGLISH_MARKERS: &[&str] = &[
    "the", "and", "of", "to", "is", "are", "was", "with", "that", "this", "for", "it", "be", "by",
    "which", "from", "have", "has", "not", "or",
];

/// Spanish words common enough to tell the language of a text by.
const SPANISH_MARKERS: &[&str] = &[
    "el", "la", "los", "las", "de", "del", "que", "y", "en", "por", "con", "para", "una", "es",
    "se", "su", "sus", "al", "lo", "como",
];

/// The language a text is written in, when it is clearly English or
/// Spanish: told by its most common words, from the first 20 000
/// characters. `None` for a short text, another language or a mix.
pub fn detect_language(text: &str) -> Option<Language> {
    let (mut english, mut spanish) = (0usize, 0usize);
    let mut word = String::new();
    let mut count = |word: &mut String| {
        if ENGLISH_MARKERS.contains(&word.as_str()) {
            english += 1;
        }
        if SPANISH_MARKERS.contains(&word.as_str()) {
            spanish += 1;
        }
        word.clear();
    };
    for c in text.chars().take(20_000).collect::<String>().nfd() {
        if is_combining_mark(c) {
            continue;
        }
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        } else if !word.is_empty() {
            count(&mut word);
        }
    }
    count(&mut word);
    if english + spanish < 20 {
        return None;
    }
    if spanish >= english * 3 {
        Some(Language::Spanish)
    } else if english >= spanish * 3 {
        Some(Language::English)
    } else {
        None
    }
}

/// [`tokenize`], then each term reduced to its stem in `language`.
pub fn tokenize_in(language: Option<Language>, text: &str) -> Vec<String> {
    Analysis {
        language,
        references: false,
    }
    .terms(text)
}

/// The version of the text index a namespace made now has: 2 indexes
/// references to numbered parts ([`tokenize_with_references`]). A
/// namespace an earlier release made has none (1) until its texts are
/// indexed again (setting its language, or `grafeno storage apply
/// --reindex-existing`).
pub(crate) const TEXT_VERSION: u32 = 2;

/// How a namespace's texts are cut into terms: in its language, and with
/// references to numbered parts or not (its text-index version).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Analysis {
    pub language: Option<Language>,
    pub references: bool,
}

impl Analysis {
    /// As a namespace's metadata says (none: as a new namespace).
    pub(crate) fn of(meta: Option<&crate::namespace::NamespaceMeta>) -> Self {
        match meta {
            Some(meta) => Analysis {
                language: meta.language,
                references: meta.text_version.unwrap_or(1) >= 2,
            },
            None => Analysis {
                language: None,
                references: true,
            },
        }
    }

    /// The terms a text is indexed by.
    pub fn terms(self, text: &str) -> Vec<String> {
        let terms = if self.references {
            tokenize_with_references(text)
        } else {
            tokenize(text)
        };
        self.stem(terms)
    }

    /// The terms a question asks for: its [`terms`](Self::terms), less the
    /// words that name a numbered part it also gives with its number. "¿Qué
    /// dice el artículo 4?" looks for `art_4` and not for every text that
    /// says "artículo", which a text citing many articles says many times.
    pub fn question(self, text: &str) -> Vec<String> {
        if !self.references {
            return self.terms(text);
        }
        let mut terms = tokenize_with_references(text);
        let kinds: Vec<String> = terms
            .iter()
            .filter_map(|term| term.split_once('_').map(|(kind, _)| kind.to_owned()))
            .collect();
        if !kinds.is_empty() {
            terms.retain(|term| {
                term.contains('_')
                    || !reference_kind(term).is_some_and(|kind| kinds.iter().any(|k| k == kind))
            });
        }
        self.stem(terms)
    }

    fn stem(self, mut terms: Vec<String>) -> Vec<String> {
        if let Some(language) = self.language {
            for term in &mut terms {
                // References (`art_4`) are kept as they are.
                if !term.contains('_') {
                    *term = crate::fulltext::stem_in(language, term);
                }
            }
        }
        terms
    }
}

/// How `ns`'s node texts are analyzed, as written so far in `tx`.
pub(crate) fn analysis_of(tx: &WriteTransaction, ns: &str) -> Result<Analysis> {
    let table = tx
        .open_table(crate::namespace::NAMESPACES)
        .map_err(storage)?;
    Ok(Analysis::of(
        crate::namespace::read_meta(&table, ns)?.as_ref(),
    ))
}

/// Indexes every node text of `ns` again as `analysis` says, which the
/// namespace now does: its postings and lengths are written anew.
pub(crate) fn reindex_namespace(
    tx: &WriteTransaction,
    ns: &str,
    analysis: Analysis,
) -> Result<usize> {
    let texts = texts_of(tx, ns)?;
    // Every posting of the namespace goes: they were made in another
    // language.
    {
        let mut postings = tx.open_table(POSTINGS).map_err(storage)?;
        let stale: Vec<(String, u128)> = {
            let mut stale = Vec::new();
            for item in postings.range((ns, "", 0u128)..).map_err(storage)? {
                let (key, _) = item.map_err(storage)?;
                let (key_ns, term, id) = key.value();
                if key_ns != ns {
                    break;
                }
                stale.push((term.to_owned(), id));
            }
            stale
        };
        for (term, id) in &stale {
            postings.remove((ns, term.as_str(), *id)).map_err(storage)?;
        }
    }
    let mut postings: Vec<(String, u128, u32, u32)> = Vec::new();
    let mut lengths = Vec::with_capacity(texts.len());
    let mut total_terms = 0u64;
    for (id, text) in &texts {
        let terms = analysis.terms(text);
        let length = terms.len() as u32;
        total_terms += u64::from(length);
        lengths.push((*id, length));
        for (term, frequency) in term_frequencies(&terms) {
            postings.push((term.to_owned(), *id, frequency, length));
        }
    }
    postings.sort_unstable_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    let mut table = tx.open_table(POSTINGS).map_err(storage)?;
    for (term, id, frequency, length) in &postings {
        table
            .insert((ns, term.as_str(), *id), (*frequency, *length))
            .map_err(storage)?;
    }
    drop(table);
    let mut table = tx.open_table(TEXT_LENGTHS).map_err(storage)?;
    for (id, length) in lengths {
        table.insert((ns, id), length).map_err(storage)?;
    }
    drop(table);
    tx.open_table(TEXT_STATS)
        .map_err(storage)?
        .insert(ns, (texts.len() as u64, total_terms))
        .map_err(storage)?;
    Ok(texts.len())
}

/// Splits text into lowercase terms without accents ("Canción" → "cancion").
/// Terms of one character, longer than 64, or stopwords are dropped.
///
/// Removing a node's text re-tokenizes the stored text to find its postings,
/// so changing this function requires rebuilding existing indexes.
pub fn tokenize(text: &str) -> Vec<String> {
    words_and_terms(text).1
}

/// [`tokenize`], and a term of its own for each reference to a numbered
/// part, such as "Art. 4", "artículo 20.1", "Capítulo II" or "Section 3"
/// (`art_4`, `art_20_1`, `cap_2`, `sec_3`; see [`reference`]): the number
/// alone is too short or too common to find it, the term is rare, so
/// "artículo 4" finds the text that says "Art. 4" and not every text with a
/// 4 in it. Namespaces of text-index version 2 ([`TEXT_VERSION`]) are
/// indexed so.
pub fn tokenize_with_references(text: &str) -> Vec<String> {
    let (words, mut terms) = words_and_terms(text);
    let mut at = 0;
    while at < words.len() {
        match reference(&words[at..]) {
            Some((term, used)) => {
                terms.push(term);
                at += used;
            }
            None => at += 1,
        }
    }
    terms
}

/// Every word (kept as a term or not) with the characters before it, and
/// the terms.
fn words_and_terms(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    let mut terms = Vec::new();
    let mut words: Vec<(String, String)> = Vec::new();
    let mut current = String::new();
    let mut gap = String::new();
    for c in text.nfd() {
        if is_combining_mark(c) {
            continue;
        }
        if c.is_alphanumeric() {
            current.extend(c.to_lowercase());
        } else {
            if !current.is_empty() {
                words.push((current.clone(), std::mem::take(&mut gap)));
                push_term(&mut current, &mut terms);
            }
            if gap.chars().count() < 8 {
                gap.push(c);
            }
        }
    }
    if !current.is_empty() {
        words.push((current.clone(), gap));
        push_term(&mut current, &mut terms);
    }
    (words, terms)
}

/// The kind of numbered part a word names, as the short form its terms
/// start with: articles, sections, chapters, titles, numerals, items
/// (literals, subsections) and paragraphs, in English and Spanish.
fn reference_kind(word: &str) -> Option<&'static str> {
    Some(match word {
        "art" | "arts" | "article" | "articles" | "articulo" | "articulos" => "art",
        "sec" | "secc" | "section" | "sections" | "seccion" | "secciones" => "sec",
        "cap" | "chapter" | "chapters" | "capitulo" | "capitulos" => "cap",
        "title" | "titulo" => "tit",
        "numeral" | "num" | "numero" | "number" => "num",
        "literal" | "lit" | "subsection" => "lit",
        "paragraph" | "parrafo" | "inciso" => "par",
        _ => return None,
    })
}

/// A reference at the start of `words` (each with the characters before
/// it): its term and how many words it used. The number may have parts
/// joined by dots ("20.1"), a chapter, section or title may be numbered in
/// Roman numerals (read as their value: "II" → 2), and an item may be a
/// single letter ("literal a").
fn reference(words: &[(String, String)]) -> Option<(String, usize)> {
    let kind = reference_kind(&words.first()?.0)?;
    let (number, gap) = words.get(1)?;
    // Only spaces and a dot or colon between the word and its number.
    if gap
        .chars()
        .any(|c| !(c.is_whitespace() || c == '.' || c == ':' || c == 'º' || c == '°'))
        || gap.chars().filter(|c| !c.is_whitespace()).count() > 1
    {
        return None;
    }
    let first = if number.chars().all(|c| c.is_ascii_digit()) && number.len() <= 6 {
        number.trim_start_matches('0').to_owned()
    } else if matches!(kind, "cap" | "sec" | "tit") {
        roman(number)?.to_string()
    } else if kind == "lit"
        && number.chars().count() == 1
        && number.chars().all(char::is_alphabetic)
    {
        number.clone()
    } else {
        return None;
    };
    if first.is_empty() {
        return None;
    }
    let mut term = format!("{kind}_{first}");
    let mut used = 2;
    // "20.1", "109.4": parts joined by a single dot, with nothing else.
    while let Some((part, gap)) = words.get(used) {
        if gap != "." || !part.chars().all(|c| c.is_ascii_digit()) || part.len() > 4 {
            break;
        }
        term.push('_');
        term.push_str(part);
        used += 1;
    }
    Some((term, used))
}

/// The value of a Roman numeral from 1 to 399, written in lowercase.
fn roman(word: &str) -> Option<u32> {
    if word.is_empty() || word.len() > 9 {
        return None;
    }
    let mut total = 0u32;
    let mut previous = 0u32;
    for c in word.chars().rev() {
        let value = match c {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            _ => return None,
        };
        if value < previous {
            total = total.checked_sub(value)?;
        } else {
            total += value;
            previous = value;
        }
    }
    (1..400).contains(&total).then_some(total)
}

fn push_term(current: &mut String, terms: &mut Vec<String>) {
    let chars = current.chars().count();
    if (2..=MAX_TERM_CHARS).contains(&chars) && !STOPWORDS.contains(&current.as_str()) {
        terms.push(std::mem::take(current));
    } else {
        current.clear();
    }
}

pub(crate) fn term_frequencies(terms: &[String]) -> HashMap<&str, u32> {
    let mut frequencies = HashMap::new();
    for term in terms {
        *frequencies.entry(term.as_str()).or_insert(0) += 1;
    }
    frequencies
}

/// Indexes `text` for `node`, replacing any previous text.
pub(crate) fn index(
    tx: &WriteTransaction,
    packer: &Packer,
    ns: &str,
    node: NodeId,
    text: &str,
) -> Result<()> {
    remove(tx, packer, ns, node)?;
    put(tx, packer, ns, node.as_u128(), text)?;
    index_terms(tx, ns, node, text)
}

/// The postings, length and statistics of a text already stored (a rebuild
/// leaves the text as it is stored).
pub(crate) fn index_terms(tx: &WriteTransaction, ns: &str, node: NodeId, text: &str) -> Result<()> {
    let id = node.as_u128();
    let terms = analysis_of(tx, ns)?.terms(text);
    let length = terms.len() as u32;
    let mut postings = tx.open_table(POSTINGS).map_err(storage)?;
    for (term, frequency) in term_frequencies(&terms) {
        postings
            .insert((ns, term, id), (frequency, length))
            .map_err(storage)?;
    }
    drop(postings);
    tx.open_table(TEXT_LENGTHS)
        .map_err(storage)?
        .insert((ns, id), length)
        .map_err(storage)?;
    update_stats(tx, ns, 1, i64::from(length))
}

/// Indexes many texts at once (replacing any they had): the postings are
/// sorted and written in key order, each table is opened once and the
/// statistics are updated once. Much faster than one [`index`] per text.
pub(crate) fn index_many(
    tx: &WriteTransaction,
    packer: &Packer,
    ns: &str,
    texts: &[(NodeId, String)],
) -> Result<()> {
    // Only nodes that already have a text need the slow removal.
    let existing: Vec<NodeId> = {
        let table = tx.open_table(TEXTS).map_err(storage)?;
        let values = packer
            .values_exist()
            .then(|| tx.open_table(TEXT_VALUES))
            .transpose()
            .map_err(storage)?;
        let mut existing = Vec::new();
        for (node, _) in texts {
            let key = (ns, node.as_u128());
            let packed = match &values {
                Some(values) => values.get(key).map_err(storage)?.is_some(),
                None => false,
            };
            if packed || table.get(key).map_err(storage)?.is_some() {
                existing.push(*node);
            }
        }
        existing
    };
    for node in existing {
        remove(tx, packer, ns, node)?;
    }
    let analysis = analysis_of(tx, ns)?;
    let mut postings: Vec<(String, u128, u32, u32)> = Vec::new();
    let mut lengths = Vec::with_capacity(texts.len());
    let mut total_terms = 0i64;
    for (node, text) in texts {
        let terms = analysis.terms(text);
        let length = terms.len() as u32;
        total_terms += i64::from(length);
        lengths.push((node.as_u128(), length));
        for (term, frequency) in term_frequencies(&terms) {
            postings.push((term.to_owned(), node.as_u128(), frequency, length));
        }
    }
    postings.sort_unstable_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    let mut table = tx.open_table(POSTINGS).map_err(storage)?;
    for (term, id, frequency, length) in &postings {
        table
            .insert((ns, term.as_str(), *id), (*frequency, *length))
            .map_err(storage)?;
    }
    drop(table);
    let mut sorted: Vec<&(NodeId, String)> = texts.iter().collect();
    sorted.sort_unstable_by_key(|(node, _)| *node);
    for (node, text) in &sorted {
        put(tx, packer, ns, node.as_u128(), text)?;
    }
    lengths.sort_unstable();
    let mut table = tx.open_table(TEXT_LENGTHS).map_err(storage)?;
    for (id, length) in lengths {
        table.insert((ns, id), length).map_err(storage)?;
    }
    drop(table);
    update_stats(tx, ns, texts.len() as i64, total_terms)
}

/// Removes the indexed text of `node`. Returns whether there was any.
pub(crate) fn remove(
    tx: &WriteTransaction,
    packer: &Packer,
    ns: &str,
    node: NodeId,
) -> Result<bool> {
    let id = node.as_u128();
    let Some(text) = take(tx, packer, ns, id)? else {
        return Ok(false);
    };
    let terms = analysis_of(tx, ns)?.terms(&text);
    let mut postings = tx.open_table(POSTINGS).map_err(storage)?;
    for term in term_frequencies(&terms).keys() {
        postings.remove((ns, *term, id)).map_err(storage)?;
    }
    drop(postings);
    let length = tx
        .open_table(TEXT_LENGTHS)
        .map_err(storage)?
        .remove((ns, id))
        .map_err(storage)?
        .map(|guard| guard.value())
        .unwrap_or(0);
    update_stats(tx, ns, -1, -i64::from(length))?;
    Ok(true)
}

fn update_stats(tx: &WriteTransaction, ns: &str, documents: i64, terms: i64) -> Result<()> {
    let mut stats = tx.open_table(TEXT_STATS).map_err(storage)?;
    let (current_documents, current_terms) = stats
        .get(ns)
        .map_err(storage)?
        .map(|guard| guard.value())
        .unwrap_or((0, 0));
    let next = (
        current_documents.saturating_add_signed(documents),
        current_terms.saturating_add_signed(terms),
    );
    stats.insert(ns, next).map_err(storage)?;
    Ok(())
}

pub(crate) fn text(
    texts: &impl ReadableTable<RecordKey, &'static str>,
    values: Option<&impl ReadableTable<RecordKey, &'static [u8]>>,
    ns: &str,
    node: NodeId,
) -> Result<Option<String>> {
    let key = (ns, node.as_u128());
    if let Some(values) = values
        && let Some(guard) = values.get(key).map_err(storage)?
    {
        return crate::compress::text_of(guard.value()).map(Some);
    }
    Ok(texts
        .get(key)
        .map_err(storage)?
        .map(|guard| guard.value().to_owned()))
}

/// Stores the text of `id`: in `text_values` with compression on, in
/// `texts` with it off; never in both.
pub(crate) fn put(
    tx: &WriteTransaction,
    packer: &Packer,
    ns: &str,
    id: u128,
    text: &str,
) -> Result<()> {
    let mut texts = tx.open_table(TEXTS).map_err(storage)?;
    match packer.text(ns, text) {
        Some(bytes) => {
            let mut values = tx.open_table(TEXT_VALUES).map_err(storage)?;
            values.insert((ns, id), bytes.as_slice()).map_err(storage)?;
            texts.remove((ns, id)).map_err(storage)?;
        }
        None => {
            texts.insert((ns, id), text).map_err(storage)?;
            if packer.values_exist() {
                let mut values = tx.open_table(TEXT_VALUES).map_err(storage)?;
                values.remove((ns, id)).map_err(storage)?;
            }
        }
    }
    Ok(())
}

/// Removes the stored text of `id` from whichever table holds it.
pub(crate) fn take(
    tx: &WriteTransaction,
    packer: &Packer,
    ns: &str,
    id: u128,
) -> Result<Option<String>> {
    let plain = tx
        .open_table(TEXTS)
        .map_err(storage)?
        .remove((ns, id))
        .map_err(storage)?
        .map(|guard| guard.value().to_owned());
    if !packer.values_exist() {
        return Ok(plain);
    }
    let packed = tx
        .open_table(TEXT_VALUES)
        .map_err(storage)?
        .remove((ns, id))
        .map_err(storage)?
        .map(|guard| crate::compress::text_of(guard.value()))
        .transpose()?;
    Ok(packed.or(plain))
}

/// Every stored text of `ns`, in node order, from both tables.
pub(crate) fn texts_of(tx: &WriteTransaction, ns: &str) -> Result<Vec<(u128, String)>> {
    let values = crate::compress::has_table(tx, TEXT_VALUES.name())?;
    let end = format!("{ns}\0");
    let range = (ns, 0u128)..(end.as_str(), 0u128);
    let mut out = Vec::new();
    for item in tx
        .open_table(TEXTS)
        .map_err(storage)?
        .range(range.clone())
        .map_err(storage)?
    {
        let (key, value) = item.map_err(storage)?;
        out.push((key.value().1, value.value().to_owned()));
    }
    if values {
        for item in tx
            .open_table(TEXT_VALUES)
            .map_err(storage)?
            .range(range)
            .map_err(storage)?
        {
            let (key, value) = item.map_err(storage)?;
            out.push((key.value().1, crate::compress::text_of(value.value())?));
        }
    }
    out.sort_unstable_by_key(|(id, _)| *id);
    Ok(out)
}

/// The `limit` best nodes for `query` by BM25, best first.
pub(crate) fn search(
    postings: &impl ReadableTable<PostingKey, (u32, u32)>,
    stats: &impl ReadableTable<&'static str, (u64, u64)>,
    ns: &str,
    analysis: Analysis,
    query: &str,
    limit: usize,
) -> Result<Vec<Hit>> {
    let Some((documents, total_terms)) = stats.get(ns).map_err(storage)?.map(|g| g.value()) else {
        return Ok(Vec::new());
    };
    if documents == 0 || limit == 0 {
        return Ok(Vec::new());
    }
    let documents = documents as f32;
    let average_length = (total_terms as f32 / documents).max(1.0);
    let mut terms = analysis.question(query);
    terms.sort();
    terms.dedup();

    let mut scores: HashMap<u128, f32> = HashMap::new();
    for term in &terms {
        let mut matches = Vec::new();
        for item in postings
            .range((ns, term.as_str(), 0u128)..)
            .map_err(storage)?
        {
            let (key, value) = item.map_err(storage)?;
            let (key_ns, key_term, node) = key.value();
            if key_ns != ns || key_term != term {
                break;
            }
            let (frequency, length) = value.value();
            matches.push((node, frequency as f32, length as f32));
        }
        let frequency_in_docs = matches.len() as f32;
        let idf = (1.0 + (documents - frequency_in_docs + 0.5) / (frequency_in_docs + 0.5)).ln();
        for (node, frequency, length) in matches {
            let norm = K1 * (1.0 - B + B * length / average_length);
            *scores.entry(node).or_insert(0.0) += idf * frequency * (K1 + 1.0) / (frequency + norm);
        }
    }

    let mut hits: Vec<Hit> = scores
        .into_iter()
        .map(|(node, score)| Hit {
            node: NodeId::from_u128(node),
            score,
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.node.cmp(&b.node)));
    hits.truncate(limit);
    Ok(hits)
}

/// Checks the text index of a namespace against its stored texts. Returns
/// the number of indexed texts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check(
    texts: &impl ReadableTable<RecordKey, &'static str>,
    values: Option<&impl ReadableTable<RecordKey, &'static [u8]>>,
    lengths: &impl ReadableTable<RecordKey, u32>,
    postings: &impl ReadableTable<PostingKey, (u32, u32)>,
    stats: &impl ReadableTable<&'static str, (u64, u64)>,
    ns: &str,
    analysis: Analysis,
    nodes: &std::collections::HashSet<u128>,
    problems: &mut Vec<String>,
) -> Result<u64> {
    let (mut documents, mut total_terms, mut expected_postings) = (0u64, 0u64, 0u64);
    let mut one = |id: u128, text: &str, problems: &mut Vec<String>| -> Result<()> {
        let node = NodeId::from_u128(id);
        documents += 1;
        if !nodes.contains(&id) {
            problems.push(format!("text of missing node {node}"));
        }
        let terms = analysis.terms(text);
        total_terms += terms.len() as u64;
        let frequencies = term_frequencies(&terms);
        expected_postings += frequencies.len() as u64;
        let length = lengths.get((ns, id)).map_err(storage)?.map(|g| g.value());
        if length != Some(terms.len() as u32) {
            problems.push(format!(
                "text length of node {node} is {length:?}, expected {}",
                terms.len()
            ));
        }
        let expected_length = terms.len() as u32;
        for (term, frequency) in frequencies {
            let stored = postings
                .get((ns, term, id))
                .map_err(storage)?
                .map(|g| g.value());
            if stored != Some((frequency, expected_length)) {
                problems.push(format!(
                    "posting {term:?} of node {node} is {stored:?}, expected {:?}",
                    (frequency, expected_length)
                ));
            }
        }
        Ok(())
    };
    let end = format!("{ns}\0");
    let range = (ns, 0u128)..(end.as_str(), 0u128);
    for item in texts.range(range.clone()).map_err(storage)? {
        let (key, value) = item.map_err(storage)?;
        one(key.value().1, value.value(), problems)?;
    }
    if let Some(values) = values {
        for item in values.range(range).map_err(storage)? {
            let (key, value) = item.map_err(storage)?;
            let id = key.value().1;
            if texts.get((ns, id)).map_err(storage)?.is_some() {
                problems.push(format!(
                    "node {} has its text stored twice",
                    NodeId::from_u128(id)
                ));
            }
            match crate::compress::text_of(value.value()) {
                Ok(text) => one(id, &text, problems)?,
                Err(error) => problems.push(format!(
                    "the text of node {} does not decode: {error}",
                    NodeId::from_u128(id)
                )),
            }
        }
    }
    let mut actual_postings = 0u64;
    for item in postings.range((ns, "", 0u128)..).map_err(storage)? {
        let (key, _) = item.map_err(storage)?;
        if key.value().0 != ns {
            break;
        }
        actual_postings += 1;
    }
    if actual_postings != expected_postings {
        problems.push(format!(
            "{actual_postings} postings in the text index, expected {expected_postings}"
        ));
    }
    let mut actual_lengths = 0u64;
    for item in lengths.range((ns, 0u128)..).map_err(storage)? {
        let (key, _) = item.map_err(storage)?;
        if key.value().0 != ns {
            break;
        }
        actual_lengths += 1;
    }
    if actual_lengths != documents {
        problems.push(format!(
            "{actual_lengths} text lengths for {documents} texts"
        ));
    }
    let counted = stats
        .get(ns)
        .map_err(storage)?
        .map(|g| g.value())
        .unwrap_or((0, 0));
    if counted != (documents, total_terms) {
        problems.push(format!(
            "text statistics say {counted:?} (texts, terms), the index has {:?}",
            (documents, total_terms)
        ));
    }
    Ok(documents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_without_accents_or_stopwords() {
        assert_eq!(
            tokenize("La Canción de Ana: ¡Rust y Grafos 2026!"),
            vec!["cancion", "ana", "rust", "grafos", "2026"]
        );
        assert_eq!(
            tokenize("The quick brown fox, it is"),
            vec!["quick", "brown", "fox"]
        );
        assert!(tokenize("a b c").is_empty());
    }

    fn references(text: &str) -> Vec<String> {
        tokenize_with_references(text)
            .into_iter()
            .filter(|term| term.contains('_'))
            .collect()
    }

    #[test]
    fn references_to_numbered_parts_are_terms_of_their_own() {
        assert_eq!(
            references("Art. 4.- Conformación.- La Asamblea"),
            vec!["art_4"]
        );
        assert_eq!(references("¿Qué dice el artículo 4?"), vec!["art_4"]);
        assert_eq!(references("Article 12: scope"), vec!["art_12"]);
        // Parts joined by dots, with or without a space after the word.
        assert_eq!(
            references("Art.157.1.- Modelo de gestión"),
            vec!["art_157_1"]
        );
        assert_eq!(references("artículo 20.1 y 109.4"), vec!["art_20_1"]);
        // Roman numerals for chapters, sections and titles.
        assert_eq!(
            references("CAPÍTULO II, Sección IV, Title 3, Chapter xix"),
            vec!["cap_2", "sec_4", "tit_3", "cap_19"]
        );
        assert_eq!(
            references("el número 6 del artículo 120"),
            vec!["num_6", "art_120"]
        );
        assert_eq!(
            references("literal a) del numeral 3"),
            vec!["lit_a", "num_3"]
        );
        assert_eq!(references("Art. 04"), vec!["art_4"]);
    }

    #[test]
    fn words_that_only_look_like_references_give_none() {
        // A word, a long gap or a second punctuation mark in between.
        assert!(references("the art of graphs, chapter one").is_empty());
        assert!(references("Art.- 4").is_empty());
        assert!(references("sección (4)").is_empty());
        // Roman numerals only for chapters, sections and titles.
        assert!(references("artículo iv").is_empty());
        assert!(references("Art. 0").is_empty());
        // A reference keeps the ordinary terms too.
        assert_eq!(
            tokenize_with_references("Art. 4 Sede"),
            vec!["art", "sede", "art_4"]
        );
        // Plain tokenizing (namespaces an earlier release made) has none.
        assert_eq!(tokenize("Art. 4 Sede"), vec!["art", "sede"]);
    }

    #[test]
    fn the_language_of_a_text_is_told_by_its_common_words() {
        let spanish = "La Asamblea Nacional es unicameral y tiene su sede en la ciudad de Quito.             Las y los asambleístas son elegidos por un período de cuatro años, de acuerdo con la ley.";
        let english = "The assembly is unicameral and it has its seat in the city of Quito.             The members are elected for a period of four years, which is set by the law of the land.";
        assert_eq!(detect_language(&spanish.repeat(2)), Some(Language::Spanish));
        assert_eq!(detect_language(&english.repeat(2)), Some(Language::English));
        // Too short, or a mix of both.
        assert_eq!(detect_language("Hola, el mundo"), None);
        assert_eq!(detect_language(&format!("{spanish} {english}")), None);
    }

    #[test]
    fn a_question_with_a_reference_does_not_also_ask_for_its_word() {
        let spanish = Analysis {
            language: Some(Language::Spanish),
            references: true,
        };
        assert_eq!(
            spanish.question("¿Qué dice el artículo 4 sobre los artículos?"),
            vec!["dic", "art_4"]
        );
        // Without a number, the word is asked for.
        assert_eq!(
            Analysis {
                language: None,
                references: true
            }
            .question("artículos de la ley"),
            vec!["articulos", "ley"]
        );
    }

    #[test]
    fn references_are_not_stemmed() {
        assert_eq!(
            Analysis {
                language: Some(Language::Spanish),
                references: true
            }
            .terms("artículos Capítulo II"),
            vec!["articul", "capitul", "ii", "cap_2"]
        );
    }
}

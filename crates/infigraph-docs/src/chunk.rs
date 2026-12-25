use sha2::{Digest, Sha256};

use crate::extract::ExtractedDoc;
use crate::row_ids::{HeadingPath, UniqueIds};

#[derive(Debug, Clone)]
pub struct Chunk {
    /// The file, `::chunk_`, then the section's headings and an ordinal
    /// ([`UniqueIds`]), so that an edit elsewhere in the document leaves it
    /// alone. In a document without headings, a position.
    pub id: String,
    pub doc_file: String,
    /// Of `text`. The store compares chunks by it.
    pub content_hash: String,
    pub index: usize,
    pub heading: Option<String>,
    pub text: String,
    pub start_offset: usize,
    pub end_offset: usize,
    pub page: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub enum ChunkStrategy {
    HeadingBounded,
    FixedToken { size: usize, overlap: usize },
}

impl ChunkStrategy {
    pub fn for_extension(ext: &str) -> Self {
        match ext {
            "md" | "markdown" | "rst" | "adoc" | "org" | "html" | "htm" | "xml" | "xsl" | "xsd"
            | "svg" | "plist" => Self::HeadingBounded,
            _ => Self::HeadingBounded,
        }
    }
}

pub fn chunk_document(doc: &ExtractedDoc, file: &str, strategy: ChunkStrategy) -> Vec<Chunk> {
    match strategy {
        ChunkStrategy::HeadingBounded => chunk_by_headings(doc, file),
        ChunkStrategy::FixedToken { size, overlap } => chunk_by_tokens(doc, file, size, overlap),
    }
}

fn text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

const MAX_SECTION_TOKENS: usize = 512;
const SUB_CHUNK_OVERLAP: usize = 64;

/// A heading and the text up to the next one, or the text before the first.
struct Section {
    /// The headings it is under, its own last.
    path: String,
    heading: Option<String>,
    start: usize,
    end: usize,
}

/// The level of a matched heading: its `#`s, or by the line under it, 1 for
/// `===` and 2 for `---`.
fn heading_level(matched: &str) -> usize {
    match matched.bytes().take_while(|b| *b == b'#').count() {
        0 if matched.ends_with('=') => 1,
        0 => 2,
        hashes => hashes,
    }
}

fn chunk_by_headings(doc: &ExtractedDoc, file: &str) -> Vec<Chunk> {
    let text = &doc.text;
    if text.is_empty() {
        return Vec::new();
    }

    let heading_re = regex::Regex::new(r"(?m)^(#{1,6})\s+(.+)$|^([^\n]+)\n[=\-]{3,}$").unwrap();
    let mut sections: Vec<Section> = Vec::new();
    let mut last_start = 0;
    let mut last_heading: Option<String> = None;
    let mut path = HeadingPath::default();

    for m in heading_re.find_iter(text) {
        if m.start() > last_start {
            sections.push(Section {
                path: path.render(),
                heading: last_heading.clone(),
                start: last_start,
                end: m.start(),
            });
        }
        last_start = m.start();
        let heading_text = m.as_str();
        let heading = heading_text
            .trim_start_matches('#')
            .trim()
            .lines()
            .next()
            .unwrap_or("");
        path.enter(heading_level(heading_text), heading);
        last_heading = Some(heading.to_string());
    }
    if last_start < text.len() {
        sections.push(Section {
            path: path.render(),
            heading: last_heading,
            start: last_start,
            end: text.len(),
        });
    }

    // No headings found → fall back to paragraph-bounded chunking
    if sections.iter().all(|s| s.heading.is_none()) {
        return chunk_by_paragraphs(doc, file);
    }

    let mut chunks = Vec::new();
    let mut chunk_idx = 0;
    let mut ids = UniqueIds::new(format!("{file}::chunk_"));

    for section in &sections {
        let Section {
            path,
            heading,
            start,
            end,
        } = section;
        let section_text = text[*start..*end].trim();
        if section_text.is_empty() {
            continue;
        }

        let id = ids.next(path);
        let words: Vec<&str> = section_text.split_whitespace().collect();
        if words.len() <= MAX_SECTION_TOKENS {
            chunks.push(Chunk {
                id,
                doc_file: file.to_string(),
                content_hash: text_hash(section_text),
                index: chunk_idx,
                heading: heading.clone(),
                text: section_text.to_string(),
                start_offset: *start,
                end_offset: *end,
                page: None,
            });
            chunk_idx += 1;
        } else {
            let mut w_start = 0;
            let mut piece = 0;
            while w_start < words.len() {
                let w_end = (w_start + MAX_SECTION_TOKENS).min(words.len());
                let sub_text = words[w_start..w_end].join(" ");
                if !sub_text.is_empty() {
                    chunks.push(Chunk {
                        id: UniqueIds::piece(&id, piece),
                        doc_file: file.to_string(),
                        content_hash: text_hash(&sub_text),
                        index: chunk_idx,
                        heading: heading.clone(),
                        text: sub_text,
                        start_offset: *start,
                        end_offset: *end,
                        page: None,
                    });
                    chunk_idx += 1;
                    piece += 1;
                }
                if w_end >= words.len() {
                    break;
                }
                w_start = w_end - SUB_CHUNK_OVERLAP;
            }
        }
    }

    chunks
}

fn chunk_by_paragraphs(doc: &ExtractedDoc, file: &str) -> Vec<Chunk> {
    let text = &doc.text;
    if text.is_empty() {
        return Vec::new();
    }

    let paragraphs: Vec<&str> = text
        .split("\n\n")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    if paragraphs.is_empty() {
        return chunk_by_tokens(doc, file, MAX_SECTION_TOKENS, SUB_CHUNK_OVERLAP);
    }

    // If there's only one big block with no blank lines, fall back to fixed-token
    if paragraphs.len() == 1 {
        return chunk_by_tokens(doc, file, MAX_SECTION_TOKENS, SUB_CHUNK_OVERLAP);
    }

    let mut chunks = Vec::new();
    let mut chunk_idx = 0;
    let mut current_text = String::new();
    let mut current_words = 0usize;
    let mut current_start = 0usize;

    for para in &paragraphs {
        let para_words = para.split_whitespace().count();

        // Single paragraph exceeds limit — flush current, then sub-chunk this paragraph
        if para_words > MAX_SECTION_TOKENS {
            if !current_text.is_empty() {
                let start_offset = text.find(current_text.trim()).unwrap_or(0);
                chunks.push(Chunk {
                    id: format!("{}::chunk_{}", file, chunk_idx),
                    doc_file: file.to_string(),
                    content_hash: text_hash(current_text.trim()),
                    index: chunk_idx,
                    heading: infer_heading(current_text.trim()),
                    text: current_text.trim().to_string(),
                    start_offset,
                    end_offset: start_offset + current_text.trim().len(),
                    page: None,
                });
                chunk_idx += 1;
                current_text.clear();
                current_words = 0;
            }
            let words: Vec<&str> = para.split_whitespace().collect();
            let mut w_start = 0;
            while w_start < words.len() {
                let w_end = (w_start + MAX_SECTION_TOKENS).min(words.len());
                let sub_text = words[w_start..w_end].join(" ");
                let start_offset = text.find(&sub_text).unwrap_or(0);
                chunks.push(Chunk {
                    id: format!("{}::chunk_{}", file, chunk_idx),
                    doc_file: file.to_string(),
                    content_hash: text_hash(&sub_text),
                    index: chunk_idx,
                    heading: infer_heading(&sub_text),
                    text: sub_text.clone(),
                    start_offset,
                    end_offset: start_offset + sub_text.len(),
                    page: None,
                });
                chunk_idx += 1;
                if w_end >= words.len() {
                    break;
                }
                w_start = w_end - SUB_CHUNK_OVERLAP;
            }
            continue;
        }

        // Adding this paragraph would exceed limit — flush current chunk
        if current_words + para_words > MAX_SECTION_TOKENS && !current_text.is_empty() {
            let trimmed = current_text.trim();
            let start_offset = text[current_start..]
                .find(trimmed)
                .map(|i| current_start + i)
                .unwrap_or(current_start);
            chunks.push(Chunk {
                id: format!("{}::chunk_{}", file, chunk_idx),
                doc_file: file.to_string(),
                content_hash: text_hash(trimmed),
                index: chunk_idx,
                heading: infer_heading(trimmed),
                text: trimmed.to_string(),
                start_offset,
                end_offset: start_offset + trimmed.len(),
                page: None,
            });
            chunk_idx += 1;
            current_text.clear();
            current_words = 0;
            current_start = text.find(para).unwrap_or(0);
        }

        if current_text.is_empty() {
            current_start = text.find(para).unwrap_or(0);
        }

        if !current_text.is_empty() {
            current_text.push_str("\n\n");
        }
        current_text.push_str(para);
        current_words += para_words;
    }

    // Flush remaining
    if !current_text.is_empty() {
        let trimmed = current_text.trim();
        let start_offset = text[current_start..]
            .find(trimmed)
            .map(|i| current_start + i)
            .unwrap_or(current_start);
        chunks.push(Chunk {
            id: format!("{}::chunk_{}", file, chunk_idx),
            doc_file: file.to_string(),
            content_hash: text_hash(trimmed),
            index: chunk_idx,
            heading: infer_heading(trimmed),
            text: trimmed.to_string(),
            start_offset,
            end_offset: start_offset + trimmed.len(),
            page: None,
        });
    }

    chunks
}

fn infer_heading(text: &str) -> Option<String> {
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return None;
    }
    let words: Vec<&str> = first_line.split_whitespace().collect();
    // Short first line that looks like a title (under 10 words, no trailing punctuation)
    if words.len() <= 10 && !first_line.ends_with('.') && !first_line.ends_with(',') {
        Some(first_line.to_string())
    } else {
        None
    }
}

fn chunk_by_tokens(doc: &ExtractedDoc, file: &str, size: usize, overlap: usize) -> Vec<Chunk> {
    let text = &doc.text;
    if text.is_empty() {
        return Vec::new();
    }

    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    let mut chunk_idx = 0;

    while start < words.len() {
        let end = (start + size).min(words.len());
        let chunk_text = words[start..end].join(" ");

        // Approximate byte offsets
        let start_offset = if start == 0 {
            0
        } else {
            text.find(words[start]).unwrap_or(0)
        };
        let end_offset = if end >= words.len() {
            text.len()
        } else {
            text.find(words[end.min(words.len() - 1)])
                .unwrap_or(text.len())
        };

        if !chunk_text.is_empty() {
            chunks.push(Chunk {
                id: format!("{}::chunk_{}", file, chunk_idx),
                doc_file: file.to_string(),
                content_hash: text_hash(&chunk_text),
                index: chunk_idx,
                heading: None,
                text: chunk_text,
                start_offset,
                end_offset,
                page: None,
            });
            chunk_idx += 1;
        }

        if end >= words.len() {
            break;
        }
        start = end - overlap;
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::DocFormat;
    use std::collections::{HashMap, HashSet};

    fn chunks(text: &str) -> Vec<Chunk> {
        let doc = ExtractedDoc {
            file: "d.md".to_string(),
            title: None,
            content_hash: "of the document".to_string(),
            format: DocFormat::Markdown,
            text: text.to_string(),
            page_count: None,
        };
        chunk_document(&doc, "d.md", ChunkStrategy::HeadingBounded)
    }

    fn assert_unique(chunks: &[Chunk]) {
        let ids: HashSet<&str> = chunks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), chunks.len(), "{ids:#?}");
    }

    #[test]
    fn a_new_section_renames_no_other_chunk() {
        let before = chunks("Intro.\n\n# T\n\n## a\n\nA.\n\n## b\n\nB.\n");
        let after = chunks("Intro.\n\n# T\n\n## a\n\nA.\n\n## new\n\nN.\n\n## b\n\nB.\n");
        let by_id: HashMap<&str, &str> = after
            .iter()
            .map(|c| (c.id.as_str(), c.text.as_str()))
            .collect();
        for c in &before {
            assert_eq!(by_id.get(c.id.as_str()), Some(&c.text.as_str()), "{}", c.id);
        }
        assert_eq!(after.len(), before.len() + 1);
    }

    #[test]
    fn repeated_headings_and_split_sections_have_their_own_ids() {
        let long = "word ".repeat(1_200);
        let got = chunks(&format!(
            "# A\n\n## body\n\n{long}\n\n## body\n\n{long}\n\n# B\n\n## body\n\nx\n"
        ));
        assert!(got.len() > 6, "{}", got.len());
        assert_unique(&got);
    }

    /// `Title` over `===` is a level 1 heading and over `---` a level 2 one.
    #[test]
    fn underlined_headings_nest_like_the_others() {
        let got = chunks("One\n===\n\nbody\n---\n\nx\n\nTwo\n===\n\nbody\n---\n\ny\n");
        let ids: Vec<&str> = got.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "d.md::chunk_One~0",
                "d.md::chunk_One > body~0",
                "d.md::chunk_Two~0",
                "d.md::chunk_Two > body~0"
            ]
        );
    }

    #[test]
    fn a_document_without_headings_keeps_positional_ids() {
        let ids: Vec<String> = chunks(&"word ".repeat(600))
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["d.md::chunk_0", "d.md::chunk_1"]);
    }

    /// The store compares chunks by this hash, so it must be of the chunk.
    #[test]
    fn a_chunks_hash_is_of_its_own_text() {
        let before = chunks("# T\n\n## a\n\nA.\n\n## b\n\nB.\n");
        let after = chunks("# T\n\n## a\n\nA, edited.\n\n## b\n\nB.\n");
        let changed: Vec<bool> = before
            .iter()
            .zip(&after)
            .map(|(x, y)| x.content_hash != y.content_hash)
            .collect();
        assert_eq!(changed, [false, true, false]);
    }
}

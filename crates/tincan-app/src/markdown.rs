use pulldown_cmark::{Event, Parser, Tag, TagEnd};

#[derive(Debug, Clone)]
pub struct ParsedMdBlock {
    /// "paragraph" | "heading" | "code" | "quote" | "bullet"
    pub kind: String,
    pub text: String,
    pub bold: bool,
    pub italic: bool,
}

/// Parses Markdown text into structured blocks for native Slint rendering.
pub fn parse_markdown_blocks(input: &str) -> Vec<ParsedMdBlock> {
    let parser = Parser::new(input);
    let mut blocks: Vec<ParsedMdBlock> = Vec::new();

    let mut cur_kind = "paragraph".to_string();
    let mut cur_text = String::new();
    let mut in_bold = false;
    let mut in_italic = false;
    let mut block_has_bold = false;
    let mut block_has_italic = false;
    let mut in_code_block = false;
    let mut in_quote = false;
    let mut in_item = false;

    let flush = |blocks: &mut Vec<ParsedMdBlock>,
                 kind: &str,
                 text: &mut String,
                 bold: &mut bool,
                 italic: &mut bool| {
        let trimmed = if kind == "code" {
            text.trim_end_matches('\n').to_string()
        } else {
            text.trim().to_string()
        };
        if !trimmed.is_empty() {
            blocks.push(ParsedMdBlock {
                kind: kind.to_string(),
                text: trimmed,
                bold: *bold,
                italic: *italic,
            });
        }
        text.clear();
        *bold = false;
        *italic = false;
    };

    for event in parser {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                flush(&mut blocks, &cur_kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                cur_kind = "heading".into();
                block_has_bold = true;
            }
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut blocks, "heading", &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                cur_kind = "paragraph".into();
            }
            Event::Start(Tag::CodeBlock(_)) => {
                flush(&mut blocks, &cur_kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_code_block = true;
                cur_kind = "code".into();
            }
            Event::End(TagEnd::CodeBlock) => {
                flush(&mut blocks, "code", &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_code_block = false;
                cur_kind = "paragraph".into();
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut blocks, &cur_kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_quote = true;
                cur_kind = "quote".into();
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut blocks, "quote", &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_quote = false;
                cur_kind = "paragraph".into();
            }
            Event::Start(Tag::Item) => {
                flush(&mut blocks, &cur_kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_item = true;
                cur_kind = "bullet".into();
            }
            Event::End(TagEnd::Item) => {
                flush(&mut blocks, "bullet", &mut cur_text, &mut block_has_bold, &mut block_has_italic);
                in_item = false;
                cur_kind = "paragraph".into();
            }
            Event::Start(Tag::Paragraph) => {
                if !in_quote && !in_item {
                    cur_kind = "paragraph".into();
                }
            }
            Event::End(TagEnd::Paragraph) => {
                let kind = if in_quote {
                    "quote"
                } else if in_item {
                    "bullet"
                } else {
                    "paragraph"
                };
                flush(&mut blocks, kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);
            }
            Event::Start(Tag::Strong) => {
                in_bold = true;
            }
            Event::End(TagEnd::Strong) => {
                in_bold = false;
            }
            Event::Start(Tag::Emphasis) => {
                in_italic = true;
            }
            Event::End(TagEnd::Emphasis) => {
                in_italic = false;
            }
            Event::Text(t) => {
                if in_bold && cur_text.trim().is_empty() {
                    block_has_bold = true;
                }
                if in_italic && cur_text.trim().is_empty() {
                    block_has_italic = true;
                }
                cur_text.push_str(&t);
            }
            Event::Code(c) => {
                cur_text.push('`');
                cur_text.push_str(&c);
                cur_text.push('`');
            }
            Event::SoftBreak => {
                if in_code_block {
                    cur_text.push('\n');
                } else {
                    cur_text.push('\n');
                }
            }
            Event::HardBreak => {
                cur_text.push('\n');
            }
            _ => {}
        }
    }

    flush(&mut blocks, &cur_kind, &mut cur_text, &mut block_has_bold, &mut block_has_italic);

    if blocks.is_empty() && !input.trim().is_empty() {
        blocks.push(ParsedMdBlock {
            kind: "paragraph".into(),
            text: input.trim().to_string(),
            bold: false,
            italic: false,
        });
    }
    blocks
}

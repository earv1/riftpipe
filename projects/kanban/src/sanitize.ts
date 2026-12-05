import DOMPurify from "dompurify";

const MD_TAGS = [
  "a",
  "blockquote",
  "br",
  "code",
  "del",
  "div",
  "em",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "hr",
  "img",
  "li",
  "ol",
  "p",
  "pre",
  "s",
  "span",
  "strong",
  "table",
  "tbody",
  "td",
  "th",
  "thead",
  "tr",
  "ul",
];

const MD_ATTR = [
  "href",
  "target",
  "rel",
  "title",
  "alt",
  "class",
  "data-md",
  "data-lang",
  "data-attachment",
  "start",
];

export function sanitizeMarkdownHtml(html: string): string {
  return DOMPurify.sanitize(html, {
    ALLOWED_TAGS: MD_TAGS,
    ALLOWED_ATTR: MD_ATTR,
    ALLOW_DATA_ATTR: false,
    ALLOWED_URI_REGEXP: /^(?:https?:|mailto:)/i,
    // DOMPurify tests every allowed attribute outside its URI-safe list against
    // ALLOWED_URI_REGEXP, so these non-URL attributes would be dropped without this.
    ADD_URI_SAFE_ATTR: ["target", "rel", "data-md", "data-lang", "data-attachment", "start"],
    FORBID_ATTR: ["src", "srcset", "style"],
  });
}

export function sanitizeHighlightHtml(html: string): string {
  return DOMPurify.sanitize(html, {
    ALLOWED_TAGS: ["span"],
    ALLOWED_ATTR: ["class"],
    ALLOW_DATA_ATTR: false,
  });
}

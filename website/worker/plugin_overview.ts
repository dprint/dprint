// renders the overview a plugin writes for its page on dprint.dev, which is
// markdown in the `x-overview` of its schema.json

// @ts-types="npm:@types/markdown-it@14.1.2"
import markdownIt from "markdown-it";
import anchor from "markdown-it-anchor";
import { highlightCode } from "./highlight.ts";

/** The longest overview that's rendered, which is far more than a page needs. */
export const MAX_OVERVIEW_LENGTH = 100_000;

// the sites an overview can link to, which are trusted with or without a `www.`
const trustedHosts = new Set([
  "dprint.dev",
  "plugins.dprint.dev",
  "github.com",
  "npmjs.com",
  // the sites of the tools that dprint's plugins wrap or are based on
  "biomejs.dev",
  "bun.com",
  "clang.llvm.org",
  "docs.astral.sh",
  "docs.docker.com",
  "kdl.dev",
  "oxc.rs",
  "prettier.io",
  "tidy.lukeed.com",
  "toml.io",
  "typst.app",
  "cedarpolicy.com",
]);

const markdown = markdownIt({
  // the overview comes from a plugin, so it can't have html
  html: false,
  linkify: true,
  highlight(code, language) {
    const highlighted = highlightCode(code, language);
    return highlighted == null
      ? ""
      : `<pre><code class="hljs language-${highlighted.language}">${highlighted.html}</code></pre>`;
  },
});

// the page's name is its only h1, so an overview's h1 is an h2
markdown.core.ruler.push("overview_heading_level", (state) => {
  for (const token of state.tokens) {
    if ((token.type === "heading_open" || token.type === "heading_close") && token.tag === "h1") {
      token.tag = "h2";
    }
  }
});
// the same headings as the site's markdown pages (see _config.ts), which is
// after the h1s are h2s so they get links too
markdown.use(anchor, { level: 2, permalink: anchor.permalink.headerLink() });

// the overview comes from a plugin, so it can't show images (which could
// track the page's visitors) and only links to trusted sites
markdown.core.ruler.push("overview_trusted_content", (state) => {
  for (const blockToken of state.tokens) {
    if (blockToken.type !== "inline" || blockToken.children == null) {
      continue;
    }
    // the depth of each untrusted link that's open, so its close is removed too
    const untrustedLinkDepths: boolean[] = [];
    blockToken.children = blockToken.children.flatMap((token) => {
      if (token.type === "image") {
        // shows its alt text, which is the text of its children
        const text = new state.Token("text", "", 0);
        text.content = token.children?.map((child) => child.content).join("") ?? token.content;
        return [text];
      } else if (token.type === "link_open") {
        const url = getTrustedUrl(token.attrGet("href") ?? "");
        untrustedLinkDepths.push(url == null);
        if (url == null) {
          return [];
        }
        if (url.host !== "dprint.dev") {
          // other sites don't get the page's referrer or a window to it
          token.attrSet("rel", "noopener noreferrer");
        }
        return [token];
      } else if (token.type === "link_close") {
        return untrustedLinkDepths.pop() ? [] : [token];
      }
      return [token];
    });
  }
});

/**
 * Gets the markdown of the overview in a plugin's schema.json, which is in
 * the schema under the config key when the plugin's configuration is nested
 * under one (like `x-sections`), or at the root otherwise.
 */
export function getPluginOverview(rootSchema: unknown, configKey?: string): string | undefined {
  let schema = rootSchema;
  if (configKey != null) {
    const properties = getObjectProperty(rootSchema, "properties");
    const nested = getObjectProperty(properties, configKey);
    if (isObject(nested) && (Object.hasOwn(nested, "properties") || Object.hasOwn(nested, "x-overview"))) {
      schema = nested;
    }
  }
  const overview = getObjectProperty(schema, "x-overview");
  return typeof overview === "string" && overview.trim().length > 0 ? overview : undefined;
}

/** Renders an overview's markdown as the html of a plugin page's content. */
export function renderPluginOverviewHtml(overview: string) {
  return markdown.render(overview);
}

/**
 * Gets the url of a link in an overview when it's to a trusted site, which is
 * a page on dprint.dev (ex. `/config/` or `#options`), plugins.dprint.dev,
 * GitHub, npm, or the site of a tool that one of dprint's plugins wraps.
 */
export function getTrustedUrl(href: string): URL | undefined {
  let url: URL;
  try {
    // a relative link is to dprint.dev
    url = new URL(href, "https://dprint.dev/plugins/");
  } catch {
    return undefined;
  }
  if (url.protocol !== "https:" || url.username !== "" || url.password !== "" || url.port !== "") {
    return undefined;
  }
  return trustedHosts.has(url.hostname.replace(/^www\./, "")) ? url : undefined;
}

// the schema comes from a plugin, so it's checked to be an object and looked
// up without the prototype (ex. `constructor`)
function getObjectProperty(value: unknown, name: string): unknown {
  return isObject(value) && Object.hasOwn(value, name) ? value[name] : undefined;
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value != null && !Array.isArray(value);
}

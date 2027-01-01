import { strictEqual } from "node:assert/strict";
import { getPluginOverview, getTrustedUrl, renderPluginOverviewHtml } from "./plugin_overview.ts";

Deno.test("gets the overview of a schema", () => {
  strictEqual(getPluginOverview({ "x-overview": "Formats code." }), "Formats code.");
  strictEqual(getPluginOverview({ properties: {} }), undefined);
  strictEqual(getPluginOverview({ "x-overview": " \n" }), undefined);
  strictEqual(getPluginOverview({ "x-overview": 5 }), undefined);
  strictEqual(getPluginOverview(null), undefined);
  strictEqual(getPluginOverview("text"), undefined);
});

Deno.test("gets the overview under the config key", () => {
  const nested = { "x-overview": "Root.", properties: { cmakefmt: { "x-overview": "Nested." } } };
  strictEqual(getPluginOverview(nested, "cmakefmt"), "Nested.");

  // a nested schema without its own overview doesn't fall back to the root overview
  const nestedWithoutOverview = {
    "x-overview": "Root.",
    properties: { cmakefmt: { properties: { lineWidth: { type: "number" } } } },
  };
  strictEqual(getPluginOverview(nestedWithoutOverview, "cmakefmt"), undefined);

  // an unwrapped schema falls back to the root overview
  const unwrapped = { "x-overview": "Root.", properties: { lineWidth: { type: "number" } } };
  strictEqual(getPluginOverview(unwrapped, "jolt"), "Root.");
  strictEqual(getPluginOverview({ "x-overview": "Root." }, "jolt"), "Root.");
  strictEqual(getPluginOverview({ "x-overview": "Root.", properties: { jolt: { type: "boolean" } } }, "jolt"), "Root.");
  strictEqual(getPluginOverview({ "x-overview": "Root.", properties: { jolt: [] } }, "jolt"), "Root.");

  // prototype keys aren't read from properties
  strictEqual(getPluginOverview(unwrapped, "constructor"), "Root.");
  strictEqual(getPluginOverview({ properties: { lineWidth: { type: "number" } } }, "constructor"), undefined);
});

Deno.test("renders headings like the site's markdown pages", () => {
  strictEqual(
    renderPluginOverviewHtml("## Install and Setup"),
    `<h2 id="install-and-setup" tabindex="-1"><a class="header-anchor" href="#install-and-setup">Install and Setup</a></h2>\n`,
  );
  // the page's name is its h1
  strictEqual(
    renderPluginOverviewHtml("# Title"),
    `<h2 id="title" tabindex="-1"><a class="header-anchor" href="#title">Title</a></h2>\n`,
  );
});

Deno.test("highlights code blocks", () => {
  strictEqual(
    renderPluginOverviewHtml("```json\n{ \"a\": 1 }\n```"),
    `<pre><code class="hljs language-json"><span class="hljs-punctuation">{</span> <span class="hljs-attr">&quot;a&quot;</span>`
      + `<span class="hljs-punctuation">:</span> <span class="hljs-number">1</span> <span class="hljs-punctuation">}</span>\n</code></pre>\n`,
  );
  strictEqual(
    renderPluginOverviewHtml("```shellsession\n$ dprint fmt <a>\n```"),
    `<pre><code class="language-shellsession">$ dprint fmt &lt;a&gt;\n</code></pre>\n`,
  );
});

Deno.test("doesn't render html", () => {
  strictEqual(
    renderPluginOverviewHtml(`<script>alert(1)</script>\n\nText <img src="https://example.com/a.png" onerror="alert(1)">`),
    `<p>&lt;script&gt;alert(1)&lt;/script&gt;</p>\n`
      + `<p>Text &lt;img src=&quot;https://example.com/a.png&quot; onerror=&quot;alert(1)&quot;&gt;</p>\n`,
  );
});

Deno.test("renders an image as its alt text", () => {
  strictEqual(renderPluginOverviewHtml("![The *logo*](https://example.com/a.png)"), "<p>The logo</p>\n");
  strictEqual(renderPluginOverviewHtml("![](https://github.com/a.png)"), "<p></p>\n");
  // an image in a link
  strictEqual(
    renderPluginOverviewHtml("[![badge](https://example.com/a.svg)](https://github.com/a/b)"),
    `<p><a href="https://github.com/a/b" rel="noopener noreferrer">badge</a></p>\n`,
  );
});

Deno.test("only links to trusted sites", () => {
  strictEqual(
    renderPluginOverviewHtml("[config](/config/) and [options](#options) and [plugin](https://plugins.dprint.dev/a/b/latest.json)"),
    `<p><a href="/config/">config</a> and <a href="#options">options</a> and `
      + `<a href="https://plugins.dprint.dev/a/b/latest.json" rel="noopener noreferrer">plugin</a></p>\n`,
  );
  strictEqual(
    renderPluginOverviewHtml("[repo](https://github.com/a/b) and [package](https://www.npmjs.com/package/a)"),
    `<p><a href="https://github.com/a/b" rel="noopener noreferrer">repo</a> and `
      + `<a href="https://www.npmjs.com/package/a" rel="noopener noreferrer">package</a></p>\n`,
  );
  strictEqual(
    renderPluginOverviewHtml("[a *b*](https://example.com) [c](//example.com) [d](http://github.com) [e](javascript:alert(1))"),
    `<p>a <em>b</em> c d [e](javascript:alert(1))</p>\n`,
  );
  // urls that are linkified and autolinks
  strictEqual(
    renderPluginOverviewHtml("https://example.com <https://example.com/a> https://github.com/a/b"),
    `<p>https://example.com https://example.com/a <a href="https://github.com/a/b" rel="noopener noreferrer">https://github.com/a/b</a></p>\n`,
  );
});

Deno.test("gets the url of a trusted link", () => {
  strictEqual(getTrustedUrl("/config/")?.href, "https://dprint.dev/config/");
  strictEqual(getTrustedUrl("../typescript/")?.href, "https://dprint.dev/typescript/");
  strictEqual(getTrustedUrl("https://github.com/a")?.href, "https://github.com/a");
  strictEqual(getTrustedUrl("https://biomejs.dev/")?.href, "https://biomejs.dev/");
  strictEqual(getTrustedUrl("https://evil.biomejs.dev/"), undefined);
  // with or without a www
  strictEqual(getTrustedUrl("https://npmjs.com/package/a")?.href, "https://npmjs.com/package/a");
  strictEqual(getTrustedUrl("https://www.npmjs.com/package/a")?.href, "https://www.npmjs.com/package/a");
  strictEqual(getTrustedUrl("https://www.github.com/a")?.href, "https://www.github.com/a");
  strictEqual(getTrustedUrl("https://www.www.github.com/a"), undefined);
  strictEqual(getTrustedUrl("https://www.example.com/a"), undefined);
  strictEqual(getTrustedUrl("https://user@github.com/a"), undefined);
  strictEqual(getTrustedUrl("https://github.com:8080/a"), undefined);
  strictEqual(getTrustedUrl("https://github.com.example.com/a"), undefined);
  strictEqual(getTrustedUrl("https://gist.github.com/a"), undefined);
  strictEqual(getTrustedUrl("mailto:a@github.com"), undefined);
  strictEqual(getTrustedUrl("//example.com/a"), undefined);
});

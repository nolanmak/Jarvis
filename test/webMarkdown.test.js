const test = require('node:test');
const assert = require('node:assert/strict');
const { renderMarkdown, renderPlainText, escapeHtml } = require('../dist/web/markdown.logic');

const ATTACHMENT = '<p class="attachment">Attachment, available in Discord</p>';

test('escapeHtml escapes every HTML-significant character', () => {
  assert.equal(escapeHtml(`<a href="x" onclick='y'>&amp;</a>`),
    '&lt;a href=&quot;x&quot; onclick=&#39;y&#39;&gt;&amp;amp;&lt;/a&gt;');
});

test('renderPlainText escapes and keeps line breaks without markdown', () => {
  assert.equal(renderPlainText('**hi** <b>\nthere'), '**hi** &lt;b&gt;<br>there');
  assert.equal(renderPlainText('a\r\nb'), 'a<br>b');
});

test('paragraphs split on blank lines and keep soft breaks', () => {
  assert.equal(renderMarkdown('one\ntwo\n\nthree'), '<p>one<br>two</p>\n<p>three</p>');
  assert.equal(renderMarkdown(''), '');
  assert.equal(renderMarkdown('  \n\n'), '');
});

test('bold, italic and inline code', () => {
  assert.equal(renderMarkdown('**b** and *i* and `x*y*z`'),
    '<p><strong>b</strong> and <em>i</em> and <code>x*y*z</code></p>');
});

test('unordered and ordered lists', () => {
  assert.equal(renderMarkdown('- a\n- **b**\n\n1. one\n2) two'),
    '<ul><li>a</li><li><strong>b</strong></li></ul>\n<ol><li>one</li><li>two</li></ol>');
  assert.equal(renderMarkdown('intro\n* x\n+ y'), '<p>intro</p>\n<ul><li>x</li><li>y</li></ul>');
});

test('fenced code keeps contents escaped and literal, with an optional language', () => {
  assert.equal(renderMarkdown('```ts\nconst a = **1** < 2;\n```'),
    '<pre><code class="language-ts">const a = **1** &lt; 2;</code></pre>');
  assert.equal(renderMarkdown('```\nplain\n```\nafter'), '<pre><code>plain</code></pre>\n<p>after</p>');
});

test('http(s) links get rel and target; everything else is plain text', () => {
  assert.equal(renderMarkdown('see [docs](https://example.com/a_b*c*?x=1&y=2)'),
    '<p>see <a href="https://example.com/a_b*c*?x=1&amp;y=2" rel="noopener noreferrer" target="_blank">docs</a></p>');
  assert.equal(renderMarkdown('[x](http://example.com)'),
    '<p><a href="http://example.com" rel="noopener noreferrer" target="_blank">x</a></p>');
  assert.equal(renderMarkdown('[x](/relative)'), '<p>[x](/relative)</p>');
  assert.equal(renderMarkdown('[x](mailto:a@example.com)'), '<p>[x](mailto:a@example.com)</p>');
});

test('ATTACH lines render as a Discord pointer and never leak the path', () => {
  assert.equal(renderMarkdown('ATTACH: /home/owner/secret.pdf'), ATTACHMENT);
  assert.equal(renderMarkdown('here:\nATTACH:/tmp/a.png\nbye'), `<p>here:</p>\n${ATTACHMENT}\n<p>bye</p>`);
  assert.equal(renderMarkdown('- item\nATTACH: x'), `<ul><li>item</li></ul>\n${ATTACHMENT}`);
});

// #2856: headings and GFM pipe tables (live QA showed them as raw text).
test('# to #### headings render as h3 to h6 inside the bubble', () => {
  assert.equal(renderMarkdown('# One'), '<h3>One</h3>');
  assert.equal(renderMarkdown('## QA heading'), '<h4>QA heading</h4>');
  assert.equal(renderMarkdown('### Three ###'), '<h5>Three</h5>');
  assert.equal(renderMarkdown('#### **Four** `x`'), '<h6><strong>Four</strong> <code>x</code></h6>');
  assert.equal(renderMarkdown('intro\n## Next\nbody'), '<p>intro</p>\n<h4>Next</h4>\n<p>body</p>');
  assert.equal(renderMarkdown('- a\n## H'), '<ul><li>a</li></ul>\n<h4>H</h4>');
  // Not headings: no space, too many hashes, or inside a code fence.
  assert.equal(renderMarkdown('#hashtag'), '<p>#hashtag</p>');
  assert.equal(renderMarkdown('##### five'), '<p>##### five</p>');
  assert.equal(renderMarkdown('```\n## code\n```'), '<pre><code>## code</code></pre>');
  assert.equal(renderMarkdown('## <script>alert(1)</script>'), '<h4>&lt;script&gt;alert(1)&lt;/script&gt;</h4>');
});

const TABLE = (head, body) => `<div class="j-table"><table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table></div>`;

test('GFM pipe tables render as a scrollable table', () => {
  assert.equal(renderMarkdown('| Fruit | Color |\n| --- | --- |\n| Apple | Red |\n| **Lime** | [green](https://example.com) |'),
    TABLE('<th>Fruit</th><th>Color</th>',
      '<tr><td>Apple</td><td>Red</td></tr>' +
      '<tr><td><strong>Lime</strong></td><td><a href="https://example.com" rel="noopener noreferrer" target="_blank">green</a></td></tr>'));
  // Outer pipes are optional; alignment comes from the delimiter row.
  assert.equal(renderMarkdown('a | b | c\n:--- | :---: | ---:\n1 | 2 | 3'),
    TABLE('<th>a</th><th class="align-center">b</th><th class="align-right">c</th>',
      '<tr><td>1</td><td class="align-center">2</td><td class="align-right">3</td></tr>'));
  // Short rows are padded, long rows are cut, \| is a literal pipe, a header-only table is fine.
  assert.equal(renderMarkdown('| a | b |\n|---|---|\n| 1 |\n| 1 | 2 | 3 |\n| x \\| y | z |'),
    TABLE('<th>a</th><th>b</th>', '<tr><td>1</td><td></td></tr><tr><td>1</td><td>2</td></tr><tr><td>x | y</td><td>z</td></tr>'));
  assert.equal(renderMarkdown('| a |\n| --- |'), TABLE('<th>a</th>', ''));
  // The table ends at a blank line or a line without a pipe.
  assert.equal(renderMarkdown('before\n| a |\n| --- |\n| 1 |\nafter'),
    `<p>before</p>\n${TABLE('<th>a</th>', '<tr><td>1</td></tr>')}\n<p>after</p>`);
});

test('pipes without a delimiter row stay a paragraph', () => {
  assert.equal(renderMarkdown('| a | b |\n| 1 | 2 |'), '<p>| a | b |<br>| 1 | 2 |</p>');
  assert.equal(renderMarkdown('| a | b |\n| -- | -- |'), '<p>| a | b |<br>| -- | -- |</p>');
  assert.equal(renderMarkdown('use a || b'), '<p>use a || b</p>');
});

test('table cells stay escaped', () => {
  assert.equal(renderMarkdown('| <script>alert(1)</script> |\n| --- |\n| <img src=x onerror=alert(1)> |'),
    TABLE('<th>&lt;script&gt;alert(1)&lt;/script&gt;</th>', '<tr><td>&lt;img src=x onerror=alert(1)&gt;</td></tr>'));
});

// XSS corpus: no output may contain a live tag outside the whitelist, an on* attribute,
// or a non-http(s) href.
const XSS_CORPUS = [
  '<script>alert(1)</script>',
  '<SCRIPT SRC=//evil.example/x.js></SCRIPT>',
  '<img src=x onerror=alert(1)>',
  '<svg/onload=alert(1)>',
  '<a href="javascript:alert(1)">x</a>',
  '[click](javascript:alert(1))',
  '[click](JavaScript:alert(1))',
  '[click](javascript&#58;alert(1))',
  '[click](data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==)',
  '[click](vbscript:msgbox(1))',
  '[click](//evil.example)',
  '[x](https://ok.example"onmouseover="alert(1))',
  '[x](https://ok.example" onmouseover="alert(1))',
  '[<img src=x onerror=alert(1)>](https://ok.example)',
  '**<b onmouseover=alert(1)>bold</b>**',
  '`<script>alert(1)</script>`',
  '```\n<script>alert(1)</script>\n```',
  '```"><script>alert(1)</script>\nx\n```',
  '```js\n```html\n<script>alert(1)</script>\n```\n<img src=x onerror=alert(1)>\n```',
  '```\nunterminated <script>alert(1)</script>',
  '&lt;script&gt;alert(1)&lt;/script&gt;',
  '&#60;script&#62;alert(1)&#60;/script&#62;',
  '\u0000<script>alert(1)</script>\u0000',
  'ATTACH: <script>alert(1)</script>',
  'ATTACH: javascript:alert(1)',
  '- <iframe src="javascript:alert(1)"></iframe>',
  '1. <style>body{display:none}</style>',
  '<div style="background:url(javascript:alert(1))">',
  '"><svg onload=alert(1)>',
  '## <img src=x onerror=alert(1)>',
  '# [x](javascript:alert(1))',
  '| <script>alert(1)</script> | b |\n| --- | --- |\n| <img src=x onerror=alert(1)> | [x](javascript:alert(1)) |',
  '| a" onmouseover="alert(1) |\n| :---: |\n| <svg/onload=alert(1)> |',
  '| a |\n| --- |\n| ```<script>alert(1)</script>``` |',
];
const ALLOWED_TAG = /^<\/?(p|br|strong|em|code|pre|ul|ol|li|a|h[3-6]|div|table|thead|tbody|tr|th|td)(\s|>|$)/;

for (const input of XSS_CORPUS) {
  test(`XSS corpus: ${JSON.stringify(input).slice(0, 60)}`, () => {
    const html = renderMarkdown(input);
    for (const tag of html.match(/<[^>]*>?/g) ?? []) {
      assert.match(tag, ALLOWED_TAG, `unexpected tag ${tag} in ${html}`);
      assert.doesNotMatch(tag, /\son\w+\s*=/i, `event handler in ${tag}`);
      assert.doesNotMatch(tag, /style\s*=/i, `style attribute in ${tag}`);
      const attrs = tag.replace(/^<\/?\w+/, '').replace(/>$/, '').trim();
      if (tag.startsWith('<a ')) {
        assert.match(attrs, /^href="https?:\/\/[^"<>\s]*" rel="noopener noreferrer" target="_blank"$/, tag);
      } else if (tag.startsWith('<code ')) {
        assert.match(attrs, /^class="language-[\w+-]+"$/, tag);
      } else if (tag.startsWith('<p ')) {
        assert.equal(attrs, 'class="attachment"');
      } else if (tag.startsWith('<div ')) {
        assert.equal(attrs, 'class="j-table"');
      } else if (tag.startsWith('<th ') || tag.startsWith('<td ')) {
        assert.match(attrs, /^class="align-(center|right)"$/, tag);
      } else {
        assert.equal(attrs, '', `unexpected attributes in ${tag}`);
      }
    }
    assert.doesNotMatch(html, /\u0000/);
  });
}

test('XSS corpus specifics: fences, entities and attach payloads stay inert', () => {
  assert.equal(renderMarkdown('```"><script>alert(1)</script>\nx\n```'),
    '<p>```&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;<br>x</p>\n<pre><code></code></pre>');
  assert.equal(renderMarkdown('```js\n```html\n<b>\n```\nafter'),
    '<pre><code class="language-js">```html\n&lt;b&gt;</code></pre>\n<p>after</p>');
  assert.equal(renderMarkdown('```\nopen <i>\nATTACH: x'),
    '<pre><code>open &lt;i&gt;\nATTACH: x</code></pre>');
  assert.equal(renderMarkdown('&lt;script&gt;'), '<p>&amp;lt;script&amp;gt;</p>');
  assert.equal(renderMarkdown('ATTACH: <script>alert(1)</script>'), ATTACHMENT);
  assert.equal(renderMarkdown('[x](javascript:alert(1))'), '<p>[x](javascript:alert(1))</p>');
});

// Live E2E found approval previews showing Jarvis's internal draft markers
// (<!--aa:needs-input ...-->, <!--aa:assumes ...-->) as raw text.
test('stripDraftAnnotations removes aa markers, closed or unterminated', () => {
  const { stripDraftAnnotations } = require('../dist/web/markdown.logic');
  assert.equal(stripDraftAnnotations('Hi Jeffrey,\n\nBest,\nNolan\n<!--aa:needs-input\ncontext|terms unknown\n-->'), 'Hi Jeffrey,\n\nBest,\nNolan');
  assert.equal(stripDraftAnnotations('Skip.\n<!--aa:assumes sender is a bot-->\nMore'), 'Skip.\n\nMore');
  assert.equal(stripDraftAnnotations('Body\n<!--aa:needs-input\ncut off'), 'Body');
  assert.equal(stripDraftAnnotations('Keep <!-- normal comment --> text'), 'Keep <!-- normal comment --> text');
});

// A bare URL in an answer was plain text: only `[label](url)` was clickable,
// and Jarvis usually writes plain URLs (for example Gmail links).
test('bare http(s) URLs are clickable links', () => {
  const a = (u, label = u) => `<a href="${u}" rel="noopener noreferrer" target="_blank">${label}</a>`;
  assert.equal(
    renderMarkdown('Email: https://mail.google.com/mail/?authuser=a%40b.com#all/1a1b6e'),
    `<p>Email: ${a('https://mail.google.com/mail/?authuser=a%40b.com#all/1a1b6e')}</p>`,
  );
  // Trailing sentence punctuation is not part of the URL.
  assert.equal(renderMarkdown('See https://example.com/x.'), `<p>See ${a('https://example.com/x')}.</p>`);
  assert.equal(renderMarkdown('(https://example.com/y)'), `<p>(${a('https://example.com/y')})</p>`);
  // An escaped & stays escaped in the href (the browser decodes it).
  assert.equal(renderMarkdown('https://e.com/?a=1&b=2'), `<p>${a('https://e.com/?a=1&amp;b=2')}</p>`);
  // Markup right after a URL never becomes part of it.
  assert.equal(renderMarkdown('https://e.com/z<b>'), `<p>${a('https://e.com/z')}&lt;b&gt;</p>`);
  // Lists and existing markdown links are unchanged; code is never linked.
  assert.equal(renderMarkdown('- https://e.com/l'), `<ul><li>${a('https://e.com/l')}</li></ul>`);
  assert.equal(renderMarkdown('[site](https://e.com/m)'), `<p>${a('https://e.com/m', 'site')}</p>`);
  assert.equal(renderMarkdown('`https://e.com/c`'), '<p><code>https://e.com/c</code></p>');
  assert.equal(renderMarkdown('javascript:alert(1) ftp://e.com'), '<p>javascript:alert(1) ftp://e.com</p>');
  // Underscores and asterisks in a URL are not emphasis.
  assert.equal(renderMarkdown('https://e.com/a_b*c*d'), `<p>${a('https://e.com/a_b*c*d')}</p>`);
});

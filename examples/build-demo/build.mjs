// The same four jobs run in the playground and on a Node.js worker.
export function html(markdown) {
  return markdown.split(/\r?\n/).filter(line => line.trim()).map(line => {
    const [, hashes, body] = /^(?:(#{1,2}) +)?([\s\S]*)$/u.exec(line);
    const tag = hashes ? "h" + hashes.length : "p";
    const text = body.trim().replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
    return `<${tag}>${text}</${tag}>`;
  }).join("\n");
}

export function css(source) {
  const match = /^\s*:root\s*\{\s*--accent\s*:\s*(#[\da-f]{6})\s*;?\s*\}\s*$/i.exec(source);
  if (!match) throw Error("theme.css requires one --accent color in #RRGGBB format.");
  return `body{background:#101215;color:#f4f6fa;font:18px/1.5 system-ui;margin:12vh auto;padding:24px;max-width:640px}
main{border-top:5px solid ${match[1]}}h1{font-size:3em;letter-spacing:-.05em}h2{color:${match[1]}}`;
}

export function test(markup, style) {
  if ((markup.match(/<h1>/g) || []).length !== 1 || markup.includes("<h1></h1>")) {
    throw Error("Expected one # heading in index.md");
  }
  if (!style.includes("h2{color:")) throw Error("Missing heading color");
  return {markup, style};
}

export function bundle({markup, style}) {
  const title = markup.match(/<h1>(.*?)<\/h1>/s)[1];
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${title}</title>
<style>${style}</style>
</head>
<body><main>
${markup}
</main></body>
</html>
`;
}

const fs = require("node:fs");
const path = require("node:path");
const { unescape: decodePath } = require("node:querystring");

function checkLinks(params, onError) {
  const directory = path.dirname(params.name);
  function visit(token) {
    if (token.type !== "resourceDestinationString") {
      token.children.forEach(visit);
      return;
    }

    const [target] = token.text.split(/[?#]/, 1);
    if (!target || /^(?:[a-z][a-z0-9+.-]*:|\/)/i.test(target)) {
      return;
    }

    // Markdown escapes ASCII punctuation. URL decoding must also allow literal '%'.
    const file = decodePath(target.replace(/\\([!-/:-@[-`{-~])/g, "$1"));
    if (!fs.existsSync(path.join(directory, file))) {
      onError({
        lineNumber: token.startLine,
        range: [token.startColumn, token.text.length],
        detail: `Target '${token.text}' does not exist`,
      });
    }
  }
  params.parsers.micromark.tokens.forEach(visit);
}

module.exports = {
  config: require("../../.markdownlint.json"),
  customRules: [{
    names: ["relative-link"],
    description: "Broken relative Markdown link",
    tags: ["links"],
    parser: "micromark",
    function: checkLinks,
  }],
};

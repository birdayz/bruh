# Upstream UI license texts

These are legal-text-only copies for the UI distribution notice. Whole license
files retain the upstream bytes, including their final-newline state. The
`fastdom` and `strictdom` files contain only the unchanged MIT license section
from the upstream README, beginning with `(The MIT License)`. The two W3C
license documents are plain-text renderings of official HTML legal content,
with navigation removed, HTML entities decoded, and list/paragraph formatting
represented in text; they are not byte copies of the HTML pages. The separately
identified provenance companions are audit notes, not upstream license text.
No copyright holder or year has been inferred from package metadata.

`map.json` maps exact package/version keys to relative legal-text filenames and
public source URLs for the distribution-notice collector. The
`react-remove-scroll-bar` entry includes a separate provenance qualification
before the unchanged upstream license, so the historical-version limitation
remains visible in the generated notice.

Public provenance was checked on 2026-11-04. The package versions below are the
versions audited, not a request to update dependencies. No package was installed.

## Version and source anchors

| Package | Version | npm version metadata | Verified source anchor | Local legal files |
| --- | --- | --- | --- | --- |
| `@ai-sdk/provider-utils` | 4.0.51 | [metadata][ai-meta]; no `gitHead` field | Release tag `@ai-sdk/provider-utils@4.0.51` and npm SLSA provenance both identify `6fabd709198fa0f98f4d2262bd099b52ca6a0bc6` | `ai-sdk-provider-utils-LICENSE.txt`, `APACHE-2.0.txt`, `ai-sdk-provider-utils-zod3-to-json-schema-LICENSE.txt` |
| `@bufbuild/protobuf` | 2.16.0 | [metadata][buf-meta] | `gitHead` `b3b232f7f466eda27c66e8f63c82f930578b6cc6` | `bufbuild-protobuf-LICENSE.txt`, `protobuf-GOOGLE-BSD.txt`, `protobuf-javascript-LICENSE.txt` |
| `@connectrpc/connect` | 2.2.0 | [metadata][connect-meta] | `gitHead` `378bb8fde1209afc3ab6a9b0aa97c00d0db58c24` | `connect-es-LICENSE.txt` |
| `@connectrpc/connect-web` | 2.2.0 | [metadata][connect-web-meta] | `gitHead` `378bb8fde1209afc3ab6a9b0aa97c00d0db58c24` | `connect-es-LICENSE.txt` |
| `fastdom` | 1.0.12 | [metadata][fastdom-meta] | npm artifact below; metadata `gitHead` `a7b9044d58952b970c8b918dcf0e7c8824ba0ff5` was unavailable on public GitHub | `fastdom-LICENSE.txt` |
| `strictdom` | 1.0.1 | [metadata][strictdom-meta] | `gitHead` `a3bbf19013ecc9c9d165dd4ed89e94757161443e` | `strictdom-LICENSE.txt` |
| `react-remove-scroll-bar` | 2.3.8 | [metadata][scroll-meta] | Metadata `gitHead` `b3b1287aad81def2e2ae707274b74531b61ddbaf` was unavailable on public GitHub; license-only fallback is pinned to `7301c160fda44cb8cf2b9fdfde61efad35736196` (see limitation below) | `react-remove-scroll-bar-LICENSE.txt` |
| `rehype-katex` | 7.0.1 | [metadata][rehype-meta] | `gitHead` `88a9497e1ede93b958237c85edbf5651faeca7af` | `remark-math-LICENSE.txt` |
| `remark-math` | 6.0.0 | [metadata][remark-meta] | `gitHead` `d5d0660b150810a535bbb07eac6cc96a4510aa24` | `remark-math-LICENSE.txt` |
| Copied shadcn registry UI components | Installation CLI 4.21.0, per `../../UPSTREAM.md` | [CLI metadata][shadcn-meta]; no `gitHead` field | Tag `shadcn@4.21.0` resolves via tag object `5563a4640ae559d5add7a237748637c8b3ce82b2` to commit `7c9eaba1c0a6404c990c144a654792e3313c650d`, also identified by npm SLSA provenance | `shadcn-ui-LICENSE.txt` |

The pinned `package.json` files were checked for matching name and version for
provider-utils, protobuf, both Connect packages, strictdom, rehype-katex,
remark-math, and the shadcn CLI. The two remark-math repository `license` files
are byte-identical, so one copy serves both packages. One repository license
serves both Connect packages. No separate `NOTICE` was present in the checked
source trees for these available release anchors.

Tag and provenance records:

- AI SDK tag: <https://api.github.com/repos/vercel/ai/git/ref/tags/%40ai-sdk%2Fprovider-utils%404.0.51>
- AI SDK npm provenance: <https://registry.npmjs.org/-/npm/v1/attestations/@ai-sdk%2fprovider-utils@4.0.51>
- shadcn tag: <https://api.github.com/repos/shadcn-ui/ui/git/ref/tags/shadcn%404.21.0>
- shadcn annotated tag: <https://api.github.com/repos/shadcn-ui/ui/git/tags/5563a4640ae559d5add7a237748637c8b3ce82b2>
- shadcn npm provenance: <https://registry.npmjs.org/-/npm/v1/attestations/shadcn@4.21.0>

These record the commit values reported by the public records; no independent
Sigstore signature verification was performed.

## Exact text sources

| Local file | Upstream path and pinned source URL |
| --- | --- |
| `APACHE-2.0.txt` | Canonical complete Apache 2.0 text: <https://www.apache.org/licenses/LICENSE-2.0.txt> |
| `ai-sdk-provider-utils-LICENSE.txt` | Repository `LICENSE`: <https://raw.githubusercontent.com/vercel/ai/6fabd709198fa0f98f4d2262bd099b52ca6a0bc6/LICENSE> |
| `ai-sdk-provider-utils-zod3-to-json-schema-LICENSE.txt` | Vendored converter `LICENSE`: <https://raw.githubusercontent.com/vercel/ai/6fabd709198fa0f98f4d2262bd099b52ca6a0bc6/packages/provider-utils/src/to-json-schema/zod3-to-json-schema/LICENSE> |
| `bufbuild-protobuf-LICENSE.txt` | Repository `LICENSE`: <https://raw.githubusercontent.com/bufbuild/protobuf-es/b3b232f7f466eda27c66e8f63c82f930578b6cc6/LICENSE> |
| `protobuf-GOOGLE-BSD.txt` | Original Google Protobuf `LICENSE`, at the commit referenced by the Buf varint source: <https://raw.githubusercontent.com/protocolbuffers/protobuf/8a71927d74a4ce34efe2d8769fda198f52d20d12/LICENSE> |
| `protobuf-javascript-LICENSE.txt` | Original Protobuf JavaScript `LICENSE`, at the other source commit referenced by Buf: <https://raw.githubusercontent.com/protocolbuffers/protobuf-javascript/a428c58273abad07c66071d9753bc4d1289de426/LICENSE> |
| `connect-es-LICENSE.txt` | Repository `LICENSE`: <https://raw.githubusercontent.com/connectrpc/connect-es/378bb8fde1209afc3ab6a9b0aa97c00d0db58c24/LICENSE> |
| `fastdom-LICENSE.txt` | `package/README.md`, MIT license section only, from <https://registry.npmjs.org/fastdom/-/fastdom-1.0.12.tgz> |
| `strictdom-LICENSE.txt` | `README.md`, MIT license section only: <https://raw.githubusercontent.com/wilsonpage/strictdom/a3bbf19013ecc9c9d165dd4ed89e94757161443e/README.md> |
| `react-remove-scroll-bar-LICENSE.txt` | Repository `LICENSE` in the commit that added it: <https://raw.githubusercontent.com/theKashey/react-remove-scroll-bar/7301c160fda44cb8cf2b9fdfde61efad35736196/LICENSE> |
| `remark-math-LICENSE.txt` | Repository `license`: <https://raw.githubusercontent.com/remarkjs/remark-math/88a9497e1ede93b958237c85edbf5651faeca7af/license>; byte-identical at <https://raw.githubusercontent.com/remarkjs/remark-math/d5d0660b150810a535bbb07eac6cc96a4510aa24/license> |
| `shadcn-ui-LICENSE.txt` | Repository `LICENSE.md`: <https://raw.githubusercontent.com/shadcn-ui/ui/7c9eaba1c0a6404c990c144a654792e3313c650d/LICENSE.md> |
| `react-remove-scroll-bar-PROVENANCE.txt` | Audit qualification for the [npm metadata][scroll-meta] and pinned upstream license above; not an upstream license file |
| `Node-WPT-legacy-W3C-PROVENANCE.txt` | Audit qualification for the fixture headers' reference to <https://www.w3.org/Consortium/Legal/2008/04-testsuite-copyright.html>; not an upstream license file |
| `W3C-TEST-SUITE-LICENSE-2008.txt` | Archived 2008 legal text, plain-text rendering: <https://www.w3.org/copyright/test-suite-license-2008/> |
| `W3C-BSD-LICENSE-2008.txt` | BSD legal text in effect since 2008, plain-text rendering: <https://www.w3.org/copyright/3-clause-bsd-license-2008/> |

The AI SDK repository `LICENSE` is a short Apache notice, not the complete
license. Distribute it with the full `APACHE-2.0.txt` text. Its vendored
zod3-to-json-schema converter has a separate ISC license, retained here with
both Stefan Terdell's and Vercel's notices. That file was also compared
byte-for-byte with the installed package's nested `LICENSE`.

The Buf runtime includes Google-derived code. Its pinned
[`packages/protobuf/src/wire/varint.ts`](https://github.com/bufbuild/protobuf-es/blob/b3b232f7f466eda27c66e8f63c82f930578b6cc6/packages/protobuf/src/wire/varint.ts)
contains a complete Google 2008 BSD notice matching `protobuf-GOOGLE-BSD.txt`
after removing source-comment markers and whitespace differences. That file
references the pinned Protobuf and Protobuf JavaScript commits above. Retain
both original BSD license documents, as well as Buf's Apache license. No
Google source implementation has been copied here.

The `fastdom` tarball SHA-512 integrity was checked against both npm metadata
and the checked-in lockfile:

```text
sha512-LB+xjSTEbjHE1cWsxu+tN2Xqr1kpi+V9aADI7sVM5ZMaXyYGPHULQMzpJMYqOTULK/73pUkWVzzObFRBkPr+hg==
```

The tarball's full README was byte-identical to the installed README. The
strictdom README at its metadata commit was also byte-identical to the
installed README. Only their license sections were saved here.

## Legacy Node/WPT W3C reference

The `vendored:Node-WPT-legacy-W3C` map entry includes an explicit provenance
companion followed by both recovered W3C license texts. The headers in
`crates/script/node/test/fixtures/mime-whatwg.js` and
`mime-whatwg-generated.js` cite the historical W3C policy URL and
`https://github.com/w3c/web-platform-tests/blob/88b75886e/url/urltestdata.json`.
No test implementation is included here.

The historical policy URL now redirects to
<https://www.w3.org/copyright/test-suites-licenses/>, whose restrictive option
links to a 2023 license. Instead of substituting the 2023 terms, the saved
restrictive license is W3C's official archived 2008 version, explicitly marked
as having been in effect from 20 August 2008 through 31 December 2022. The
other saved document is the W3C BSD test suite license, in effect since
20 August 2008. W3C's policy presents these as alternative licenses for
different uses, not cumulative requirements.

The archived page's status phrase "this version" links to
<https://www.w3.org/copyright/test-suite-license-2023/>, and its "Copyright FAQ"
links to <https://www.w3.org/copyright/intellectual-rights/>. Both full legal
bodies, their status lines, and the original example copyright placeholder
were retained; no fixture-specific author or copyright year was invented.
The provenance companion expressly leaves the headers' exact copied-source
and authorship correspondence unresolved. Recovering the referenced terms
does not itself resolve that fixture provenance ambiguity.

## Provenance limitations

- **fastdom:** GitHub returned 422 for the metadata commit and 404 for its raw
  README, and no `v1.0.12` release tag was available. The exact version's npm
  artifact provides the complete license, so there is no missing legal text;
  the unavailable Git commit is a source-history limitation only.
- **react-remove-scroll-bar:** GitHub returned 422 for the npm `gitHead`, raw
  license paths returned 404, and no `v2.3.8` tag was available. The npm package
  declares MIT but omits the full text. The copied file is the project's exact
  public MIT license from the 2025-05-21 `chore: add LICENSE file` commit
  `7301c160fda44cb8cf2b9fdfde61efad35736196`, not a reconstructed notice. Its
  historical correspondence to the inaccessible 2.3.8 source commit cannot be
  confirmed. That commit's parent is the public `v2.3.7` commit
  `29e9fcd1eecf7d3b77a767941c4a57fe461fc1e4`. Public master at
  `8ca9ba5ea52de03308fe8ced94f7b159a44d28ff` still declares 2.3.7 and contains
  the same license; it is not presented as the 2.3.8 release. Rechecked on
  2026-12-03: the `gitHead` still returns 422, there is still no `v2.3.8` tag,
  and the repository's current `LICENSE` is byte-identical to the saved file.
- **Copied shadcn registry components:** The installation recorded a CLI
  version, not an immutable revision for every live registry response. The
  CLI tag pins the upstream project's MIT license, but does not prove an
  exact source snapshot for the copied registry components.

The separately audited AI Elements license is outside this collection's scope.

## SHA-256 of saved legal texts and provenance companions

```text
cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30  APACHE-2.0.txt
b4f9adb7c568904834d0dd6cc98d16c390d21ca32fc17ae7a267715269bd5529  ai-sdk-provider-utils-LICENSE.txt
6dd0d97acd4d13f4608a0f530f0487e0ff20812888bd1803aecfaaa17ff0f849  ai-sdk-provider-utils-zod3-to-json-schema-LICENSE.txt
c04b4216f1cd4c5a4f7fb2f2a1b0ae70d847e9e0cac7c9dee9bf8cc03177c449  bufbuild-protobuf-LICENSE.txt
6e5e117324afd944dcf67f36cf329843bc1a92229a8cd9bb573d7a83130fea7d  protobuf-GOOGLE-BSD.txt
103441a2584cb720426c60320bcba53807024aab3080b00e0da841c305757a34  protobuf-javascript-LICENSE.txt
445e3398edab2a40d8d5e5c1a1d533af6464fbae8378ecc0caaf2668e9bbea73  connect-es-LICENSE.txt
50c0de64f5cd5e39859b43f7eca7f5843fb3c3d5ac7e34a453e27419ad51e08c  fastdom-LICENSE.txt
2c0cd14e6202a458ca4831c68bbd5c6f22458fb95e9edce3c48a25db8cbb9273  strictdom-LICENSE.txt
a79aae0c0f21990d9d963bb3c5a79cdcea9a46f8523ba55c58d7fe776b6ebc84  react-remove-scroll-bar-LICENSE.txt
cb992262f361a5359e6771c28740d33c7041e15332ae8537fae40538992591a9  remark-math-LICENSE.txt
1564074e13439397221ffd522e2e504d56561994a23d371aa5e3ad43e4f5423f  shadcn-ui-LICENSE.txt
547d259ec1a73d61d69dce595a7ceca55884ae5637404da50b241235a05897f3  react-remove-scroll-bar-PROVENANCE.txt
9589f76648374b01162717685121f88eab226fcb9cc4b1338156087bbf4582a5  Node-WPT-legacy-W3C-PROVENANCE.txt
0a4a30ec66ac77ba542a0ec32bed40f9272280e059188ef28dfb7300d0f0ce6a  W3C-TEST-SUITE-LICENSE-2008.txt
1b1e362c31660245440f89a3f4e08837fceb49ce37541bfe309fc13a52e8f321  W3C-BSD-LICENSE-2008.txt
```

[ai-meta]: https://registry.npmjs.org/@ai-sdk%2fprovider-utils/4.0.51
[buf-meta]: https://registry.npmjs.org/@bufbuild%2fprotobuf/2.16.0
[connect-meta]: https://registry.npmjs.org/@connectrpc%2fconnect/2.2.0
[connect-web-meta]: https://registry.npmjs.org/@connectrpc%2fconnect-web/2.2.0
[fastdom-meta]: https://registry.npmjs.org/fastdom/1.0.12
[strictdom-meta]: https://registry.npmjs.org/strictdom/1.0.1
[scroll-meta]: https://registry.npmjs.org/react-remove-scroll-bar/2.3.8
[rehype-meta]: https://registry.npmjs.org/rehype-katex/7.0.1
[remark-meta]: https://registry.npmjs.org/remark-math/6.0.0
[shadcn-meta]: https://registry.npmjs.org/shadcn/4.21.0

## gpt-6.2-sol (codex/default:gpt-6.2-sol:medium)

| format | n | exact, 1st answer (95% CI) | loose, 1st | exact after 1 retry | loose after retry | retry fixed | out tok/edit (median) | answer chars | tool calls |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 61 | 100% (94–100) | 100% | 100% | 100% | 0/0 | 69 (52) | 219 | 0 |
| apply_patch | 61 | 97% (89–99) | 97% | 98% | 98% | 1/1 | 150 (117) | 552 | 0 |
| udiff | 61 | 97% (89–99) | 97% | 97% | 97% | 0/0 | 301 (136) | 1083 | 0 |
| search_replace | 61 | 97% (89–99) | 97% | 98% | 98% | 1/1 | 106 (84) | 403 | 0 |
| line_range | 61 | 100% (94–100) | 100% | 100% | 100% | 0/0 | 39 (31) | 121 | 0 |
| hashline | 61 | 98% (91–100) | 98% | 98% | 98% | 0/0 | 39 (33) | 119 | 0 |
| whole | 61 | 87% (76–93) | 87% | 87% | 87% | 0/0 | 5612 (2426) | 22475 | 0 |

First-answer failure classes (whitespace = right edit, wrong trailing whitespace or line endings):

| format | no_match | ambiguous | anchor_mismatch | out_of_range | overlap | malformed | no_answer | wrong_content | whitespace |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| apply_patch | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 0 |
| udiff | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 0 |
| search_replace | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 0 |
| line_range | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| hashline | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 0 |
| whole | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 8 | 0 |

Exact on the first answer, by case category (passed/total):

| category | str_replace | apply_patch | udiff | search_replace | line_range | hashline | whole |
|---|---|---|---|---|---|---|---|
| block-rewrite | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 |
| crlf | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 |
| delete | 7/7 | 7/7 | 7/7 | 6/7 | 7/7 | 7/7 | 5/7 |
| indentation | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 |
| insert | 8/8 | 8/8 | 8/8 | 8/8 | 8/8 | 8/8 | 7/8 |
| long-file | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| multi-hunk | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 |
| multi-occurrence | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 0/1 |
| near-duplicate | 10/10 | 9/10 | 10/10 | 10/10 | 10/10 | 10/10 | 9/10 |
| rename | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 4/5 |
| single-line | 3/3 | 2/3 | 1/3 | 2/3 | 3/3 | 2/3 | 2/3 |
| tabs | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 1/2 |
| trailing-ws | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| unicode | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 |

Input size relative to the raw view (same case, str_replace prompt = 1.00):

| format | view chars | input tokens (provider-reported) |
|---|---|---|
| str_replace | 1.00 | 1.00 |
| apply_patch | 1.00 | 1.06 |
| udiff | 1.00 | 1.04 |
| search_replace | 1.00 | 1.05 |
| line_range | 1.12 | 1.18 |
| hashline | 1.19 | 1.32 |
| whole | 1.00 | 0.96 |

<details><summary>15 failed first answers</summary>

- apply_patch / go-loopvar-similar: no_match
- apply_patch / req-deep-message: wrong_content
- hashline / req-deep-message: wrong_content
- search_replace / req-deep-message: wrong_content
- search_replace / yaml-delete-job: no_match
- udiff / req-deep-message: wrong_content
- udiff / rs-message: wrong_content
- whole / make-new-target: wrong_content
- whole / req-deep-message: wrong_content
- whole / req-delete-eof: wrong_content
- whole / req-insert-method: wrong_content
- whole / req-replace-all: wrong_content
- whole / req-similar-docstring: wrong_content
- whole / rs-delete-test: wrong_content
- whole / rs-rename-field: wrong_content

</details>

## claude-sonnet-5-5 (claude-subscription/default:claude-sonnet-5-5:medium)

| format | n | exact, 1st answer (95% CI) | loose, 1st | exact after 1 retry | loose after retry | retry fixed | out tok/edit (median) | answer chars | tool calls |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 61 | 100% (94–100) | 100% | 100% | 100% | 0/0 | 164 (112) | 329 | 2 |
| apply_patch | 61 | 93% (84–97) | 93% | 97% | 97% | 2/2 | 199 (153) | 408 | 8 |
| udiff | 61 | 95% (87–98) | 95% | 97% | 97% | 1/1 | 190 (157) | 399 | 0 |
| search_replace | 61 | 84% (72–91) | 84% | 93% | 93% | 6/7 | 189 (134) | 401 | 1 |
| line_range | 61 | 93% (84–97) | 93% | 93% | 93% | 0/0 | 70 (47) | 125 | 2 |
| hashline | 61 | 90% (80–95) | 90% | 93% | 93% | 2/2 | 76 (47) | 139 | 5 |
| whole | 61 | 87% (76–93) | 95% | 87% | 95% | 0/0 | 9166 (3908) | 22468 | 0 |

First-answer failure classes (whitespace = right edit, wrong trailing whitespace or line endings):

| format | no_match | ambiguous | anchor_mismatch | out_of_range | overlap | malformed | no_answer | wrong_content | whitespace |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| apply_patch | 1 | 0 | 0 | 0 | 0 | 1 | 0 | 2 | 0 |
| udiff | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 0 |
| search_replace | 7 | 0 | 0 | 0 | 0 | 0 | 0 | 3 | 0 |
| line_range | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 4 | 0 |
| hashline | 0 | 0 | 2 | 0 | 0 | 0 | 0 | 4 | 0 |
| whole | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 3 | 5 |

Exact on the first answer, by case category (passed/total):

| category | str_replace | apply_patch | udiff | search_replace | line_range | hashline | whole |
|---|---|---|---|---|---|---|---|
| block-rewrite | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 |
| crlf | 5/5 | 5/5 | 5/5 | 5/5 | 4/5 | 5/5 | 0/5 |
| delete | 7/7 | 7/7 | 7/7 | 6/7 | 7/7 | 7/7 | 7/7 |
| indentation | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 |
| insert | 8/8 | 8/8 | 8/8 | 7/8 | 7/8 | 5/8 | 8/8 |
| long-file | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| multi-hunk | 2/2 | 2/2 | 2/2 | 1/2 | 2/2 | 1/2 | 2/2 |
| multi-occurrence | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 |
| near-duplicate | 10/10 | 9/10 | 10/10 | 8/10 | 10/10 | 10/10 | 10/10 |
| rename | 5/5 | 4/5 | 5/5 | 3/5 | 5/5 | 5/5 | 4/5 |
| single-line | 3/3 | 1/3 | 1/3 | 1/3 | 1/3 | 1/3 | 1/3 |
| tabs | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 |
| trailing-ws | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| unicode | 7/7 | 7/7 | 7/7 | 6/7 | 7/7 | 7/7 | 7/7 |

Input size relative to the raw view (same case, str_replace prompt = 1.00):

| format | view chars | input tokens (provider-reported) |
|---|---|---|
| str_replace | 1.00 | 1.00 |
| apply_patch | 1.00 | 1.17 |
| udiff | 1.00 | 1.02 |
| search_replace | 1.00 | 1.06 |
| line_range | 1.12 | 1.13 |
| hashline | 1.19 | 1.29 |
| whole | 1.00 | 0.95 |

<details><summary>30 failed first answers</summary>

- apply_patch / go-template-nth: no_match
- apply_patch / req-deep-message: wrong_content
- apply_patch / rs-message: wrong_content
- apply_patch / rs-rename-field: malformed
- hashline / go-insert-func: wrong_content
- hashline / go-insert-method: anchor_mismatch
- hashline / py-insert-function: wrong_content
- hashline / py-rename-option: anchor_mismatch
- hashline / req-deep-message: wrong_content
- hashline / rs-message: wrong_content
- line_range / crlf-go-insert: wrong_content
- line_range / py-insert-function: wrong_content
- line_range / req-deep-message: wrong_content
- line_range / rs-message: wrong_content
- search_replace / de-curly-quotes: no_match
- search_replace / go-delete-method: wrong_content
- search_replace / go-template-nth: no_match
- search_replace / go-two-messages: no_match
- search_replace / py-rename-option: no_match
- search_replace / req-deep-message: wrong_content
- search_replace / req-insert-method: no_match
- search_replace / rs-message: wrong_content
- search_replace / rs-rename-field: no_match
- search_replace / tsx-rename-const: no_match
- udiff / req-deep-message: wrong_content
- udiff / rs-message: wrong_content
- udiff / tw-rename-param: no_match
- whole / go-rename-type: wrong_content
- whole / req-deep-message: wrong_content
- whole / rs-message: wrong_content

</details>

## deepseek-flash (deepseek/default:deepseek-flash:high)

| format | n | exact, 1st answer (95% CI) | loose, 1st | exact after 1 retry | loose after retry | retry fixed | out tok/edit (median) | answer chars | tool calls |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 61 | 97% (89–99) | 97% | 97% | 97% | 0/0 | 270 (168) | 368 | 0 |
| apply_patch | 61 | 93% (84–97) | 93% | 93% | 93% | 0/0 | 355 (265) | 455 | 0 |
| udiff | 61 | 92% (82–96) | 92% | 92% | 92% | 0/0 | 546 (361) | 403 | 0 |
| search_replace | 61 | 90% (80–95) | 90% | 92% | 92% | 1/1 | 315 (218) | 475 | 0 |
| line_range | 61 | 85% (74–92) | 85% | 85% | 85% | 0/0 | 124 (108) | 128 | 0 |
| hashline | 61 | 93% (84–97) | 93% | 97% | 97% | 2/2 | 234 (119) | 121 | 0 |
| whole | 61 | 90% (80–95) | 97% | 90% | 97% | 0/0 | 6232 (2686) | 22468 | 0 |

First-answer failure classes (whitespace = right edit, wrong trailing whitespace or line endings):

| format | no_match | ambiguous | anchor_mismatch | out_of_range | overlap | malformed | no_answer | wrong_content | whitespace |
|---|---|---|---|---|---|---|---|---|---|
| str_replace | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 0 |
| apply_patch | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 4 | 0 |
| udiff | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 5 | 0 |
| search_replace | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 5 | 0 |
| line_range | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 9 | 0 |
| hashline | 0 | 0 | 2 | 0 | 0 | 0 | 0 | 2 | 0 |
| whole | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 4 |

Exact on the first answer, by case category (passed/total):

| category | str_replace | apply_patch | udiff | search_replace | line_range | hashline | whole |
|---|---|---|---|---|---|---|---|
| block-rewrite | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 |
| crlf | 5/5 | 5/5 | 4/5 | 5/5 | 5/5 | 5/5 | 1/5 |
| delete | 7/7 | 7/7 | 7/7 | 6/7 | 7/7 | 7/7 | 7/7 |
| indentation | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 | 4/4 |
| insert | 8/8 | 8/8 | 8/8 | 7/8 | 7/8 | 8/8 | 7/8 |
| long-file | 3/3 | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 |
| multi-hunk | 2/2 | 2/2 | 2/2 | 2/2 | 2/2 | 1/2 | 2/2 |
| multi-occurrence | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 | 1/1 |
| near-duplicate | 10/10 | 9/10 | 9/10 | 10/10 | 8/10 | 9/10 | 10/10 |
| rename | 4/5 | 4/5 | 4/5 | 3/5 | 2/5 | 3/5 | 5/5 |
| single-line | 2/3 | 1/3 | 2/3 | 1/3 | 1/3 | 3/3 | 2/3 |
| tabs | 2/2 | 2/2 | 1/2 | 2/2 | 2/2 | 2/2 | 2/2 |
| trailing-ws | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 |
| unicode | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 | 7/7 |

Input size relative to the raw view (same case, str_replace prompt = 1.00):

| format | view chars | input tokens (provider-reported) |
|---|---|---|
| str_replace | 1.00 | 1.00 |
| apply_patch | 1.00 | 1.05 |
| udiff | 1.00 | 1.04 |
| search_replace | 1.00 | 1.05 |
| line_range | 1.12 | 1.16 |
| hashline | 1.19 | 1.29 |
| whole | 1.00 | 0.98 |

<details><summary>32 failed first answers</summary>

- apply_patch / req-deep-message: wrong_content
- apply_patch / req-default-param: wrong_content
- apply_patch / rs-message: wrong_content
- apply_patch / rs-rename-field: wrong_content
- hashline / go-rename-method: wrong_content
- hashline / go-three-oneliners: anchor_mismatch
- hashline / rs-rename-field: wrong_content
- hashline / yaml-third-token: anchor_mismatch
- line_range / go-loopvar-similar: wrong_content
- line_range / go-rename-local: wrong_content
- line_range / go-rename-type: wrong_content
- line_range / js-hint: wrong_content
- line_range / req-deep-message: wrong_content
- line_range / req-insert-method: wrong_content
- line_range / req-similar-docstring: wrong_content
- line_range / rs-message: wrong_content
- line_range / tsx-rename-const: wrong_content
- search_replace / go-rename-type: wrong_content
- search_replace / md-list-item: no_match
- search_replace / req-deep-message: wrong_content
- search_replace / rs-delete-test: wrong_content
- search_replace / rs-message: wrong_content
- search_replace / rs-rename-field: wrong_content
- str_replace / rs-message: wrong_content
- str_replace / rs-rename-field: wrong_content
- udiff / crlf-bat-insert: wrong_content
- udiff / make-new-target: wrong_content
- udiff / req-deep-message: wrong_content
- udiff / rs-rename-field: wrong_content
- udiff / yaml-second-module: wrong_content
- whole / go-insert-method: wrong_content
- whole / req-deep-message: wrong_content

</details>


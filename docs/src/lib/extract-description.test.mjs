import assert from 'node:assert/strict'
import { test } from 'node:test'

import { extractDescriptionFromMarkdown } from './extract-description.mjs'

const describeLine = (line) => extractDescriptionFromMarkdown(`---\ntitle: t\n---\n\n${line}\n`)

test('keeps underscores inside identifiers', () => {
  assert.equal(
    describeLine('Forge 的 aster_forge_db 表通过 user_id 关联到用户记录。'),
    'Forge 的 aster_forge_db 表通过 user_id 关联到用户记录。'
  )
})

test('keeps underscores inside inline code identifiers', () => {
  assert.equal(
    describeLine('配置项 `storage_policy_id` 决定上传文件写入哪个存储策略。'),
    '配置项 storage_policy_id 决定上传文件写入哪个存储策略。'
  )
})

test('strips _emphasis_ markers', () => {
  assert.equal(describeLine('This page is _really_ about the sharing model.'), 'This page is really about the sharing model.')
})

test('strips **bold** markers', () => {
  assert.equal(describeLine('This page is **really** about the sharing model.'), 'This page is really about the sharing model.')
})

test('strips __strong__ markers', () => {
  assert.equal(describeLine('This page is __really__ about the sharing model.'), 'This page is really about the sharing model.')
})

test('strips *emphasis* markers', () => {
  assert.equal(describeLine('This page is *really* about the sharing model.'), 'This page is really about the sharing model.')
})

test('handles emphasis and identifiers in one sentence', () => {
  assert.equal(
    describeLine('**注意**：_必须_ 先设置 `max_upload_size`，再把 __default_policy__ 指向 local_fs 驱动。'),
    '注意：必须 先设置 max_upload_size，再把 default_policy 指向 local_fs 驱动。'
  )
})

test('strips emphasis wrapping an identifier with underscores', () => {
  assert.equal(describeLine('Set *user_id* before calling the share API endpoint.'), 'Set user_id before calling the share API endpoint.')
})

test('keeps angle brackets inside inline code', () => {
  assert.equal(
    describeLine('默认使用 `OUTBOUND_HTTP_USER_AGENT`（`AsterDrive/<workspace version>`）作为请求头。'),
    '默认使用 OUTBOUND_HTTP_USER_AGENT（AsterDrive/<workspace version>）作为请求头。'
  )
})

test('strips real HTML tags outside inline code', () => {
  assert.equal(
    describeLine('Press <kbd>Ctrl</kbd> and <br/> keep `Vec<u8>` intact in the description.'),
    'Press Ctrl and keep Vec<u8> intact in the description.'
  )
})

test('keeps emphasis-like markers inside inline code', () => {
  assert.equal(
    describeLine('Python 的 `__init__` 和 `**kwargs` 在描述里保持原样，不被当成强调。'),
    'Python 的 __init__ 和 **kwargs 在描述里保持原样，不被当成强调。'
  )
})

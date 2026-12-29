import { isUtf8 } from 'node:buffer'
import { execFileSync } from 'node:child_process'
import { lstatSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const [, , stage, commit] = process.argv

// Reject ambiguous paths before serializing the LF-delimited checksum list.
function checkWeb(directory) {
  if (!lstatSync(directory).isDirectory()) throw new Error('Web 目录无效')
  for (const entry of readdirSync(directory, { encoding: 'buffer', withFileTypes: true })) {
    if (!isUtf8(entry.name) || /[\\\p{Cc}]/u.test(entry.name.toString())) {
      throw new Error('Web 资源路径无效')
    }
    if (entry.isDirectory()) checkWeb(join(directory, entry.name.toString()))
    else if (!entry.isFile()) throw new Error('Web 资源必须是常规文件')
  }
}

function version(source, pattern) {
  const matches = [...source.matchAll(pattern)]
  const number = Number(matches[0]?.[1])
  if (matches.length !== 1 || !Number.isSafeInteger(number)) throw new Error('无法确定版本')
  return number
}

function protocol(app) {
  const output = execFileSync(join(stage, 'bin', app), ['--version'], { encoding: 'utf8' })
  return version(output, /\(protocol ([1-9]\d*)\)/g)
}

checkWeb(join(stage, 'web'))
const protocol_version = protocol('clowder-server')
if (protocol_version !== protocol('clowder-daemon')) throw new Error('协议版本不一致')

// These validators currently expose no schema version via their CLIs.
const server_schema = version(readFileSync('apps/server/src/db.rs', 'utf8'),
  /^pub const SCHEMA_VERSION: i64 = ([1-9]\d*);$/gm)
const chat = readFileSync('apps/daemon/src/chat.rs', 'utf8')
const daemon_chat_schema = version(chat.split('fn validate_schema(').at(1) ?? '', /^ +if version != ([1-9]\d*) \{$/gm)
if (daemon_chat_schema !== version(chat, /PRAGMA user_version = ([1-9]\d*);/g)) {
  throw new Error('Daemon 聊天库的创建与校验版本不一致')
}

const manifest = { commit, protocol_version, server_schema, daemon_chat_schema }
writeFileSync(join(stage, 'manifest.json'), JSON.stringify(manifest, null, 2) + '\n')

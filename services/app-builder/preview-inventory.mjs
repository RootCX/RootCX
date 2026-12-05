// Inventory of an already compiled, root-mounted preview. All paths refer to
// this build's frontend output. The renderer verifies each file before serving it.
import { createHash } from 'node:crypto'
import { createReadStream } from 'node:fs'
import { lstat, readdir, realpath, unlink, writeFile } from 'node:fs/promises'
import { join } from 'node:path'

async function digest(path, blocks) {
  const hash = createHash('sha256')
  let blockHash = createHash('sha256'), count = 0
  for await (const chunk of createReadStream(path)) {
    hash.update(chunk)
    if (!blocks) continue
    for (let offset = 0; offset < chunk.length;) {
      const length = Math.min(1024 * 1024 - count, chunk.length - offset)
      blockHash.update(chunk.subarray(offset, offset + length))
      count += length
      offset += length
      if (count === 1024 * 1024) {
        blocks.push(blockHash.digest('hex'))
        blockHash = createHash('sha256')
        count = 0
      }
    }
  }
  if (blocks && count) blocks.push(blockHash.digest('hex'))
  return hash.digest('hex')
}

export async function indexPreview(directory, sharedDirectory) {
  directory = await realpath(directory)
  const sharedRoot = sharedDirectory && await realpath(sharedDirectory)
  if (sharedRoot === directory) throw Error('Preview and existing frontend need separate directories')
  const files = Object.create(null)
  const duplicates = []
  async function visit(relative) {
    const entries = await readdir(join(directory, relative), { withFileTypes: true })
    for (const entry of entries.sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0)) {
      if (entry.name.startsWith('.') || entry.name.endsWith('.map')) continue
      const path = relative + entry.name
      if (path === 'assets.json') throw Error('Preview inventory filename is reserved')
      if (!/^[\w-][\w.-]*$/.test(entry.name)) throw Error('Unsupported frontend filename: ' + path)
      if (entry.isDirectory()) await visit(path + '/')
      else {
        if (!entry.isFile()) throw Error('Unexpected non-file in preview: ' + path)
        const absolute = join(directory, path)
        const { size } = await lstat(absolute)
        const blocks = size > 32 * 1024 * 1024 ? [] : undefined
        const sha256 = await digest(absolute, blocks)
        const file = { path, sha256 }
        if (blocks) Object.assign(file, { size, blocks })
        if (sharedRoot && path !== 'index.html' && !path.startsWith('root-preview/')) {
          const shared = join(sharedRoot, path)
          try {
            if (await realpath(shared) === shared && (await lstat(shared)).isFile() && await digest(shared) === sha256) {
              file.shared = true
              duplicates.push(path)
            }
          } catch (error) {
            if (error.code !== 'ENOENT' && error.code !== 'ENOTDIR') throw error
          }
        }
        files['/' + path] = file
      }
    }
  }
  await visit('')
  if (!files['/index.html']) throw Error('Missing preview entry page')
  const inventory = JSON.stringify({ version: 1, files })
  if (Object.keys(files).length > 4096 || Buffer.byteLength(inventory) > 512 * 1024)
    throw Error('Preview inventory exceeds renderer capacity')
  await writeFile(join(directory, 'assets.json'), inventory, { flag: 'wx' })
  for (const path of duplicates) await unlink(join(directory, path))
}

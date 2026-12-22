import { createHash } from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import { gunzipSync } from 'node:zlib'

import AdmZip from 'adm-zip'

// SHA-256 from MetaCubeX/mihomo release assets and their verified contents.
// Pin the extracted binaries too so that offline rebuilds can validate old sidecars.
export const stableVersion = 'v1.19.35'
export const stableAssets = {
  'win32-x64': {
    file: 'mihomo-windows-amd64-v2-v1.19.35.zip',
    archive: '51fbb44fc87c9a2f0f39b2734525114599120e9b2a0c604b921dc26a1c041186',
    binary: 'ab30f18dbe4daa7923ce119287e6493c190a63eb18ca12ecbc00ab2549ae7a89',
  },
  'win32-ia32': {
    file: 'mihomo-windows-386-v1.19.35.zip',
    archive: '0b1c077a61c8580ae5d679f48ff8366b8bfddd8862dfbdc9319b86ccce816527',
    binary: '4e04fa2d194b29da8377f945eb972a0bdde7bd20b316da4e83564d544acae57b',
  },
  'win32-arm64': {
    file: 'mihomo-windows-arm64-v1.19.35.zip',
    archive: '1c97ca17a867bad9a5052cb3a3e2773c7ae6da814acb662c6047549ed7c243d2',
    binary: '3e673a3fe151bc27648a04a48067512fc51cf2995703869d4d0ce4045b9a4d16',
  },
  'darwin-x64': {
    file: 'mihomo-darwin-amd64-v2-go122-v1.19.35.gz',
    archive: 'adaa3d0b8cd5448d3dbd8aa939cd5c1b90856d5b1889d4bf3d7dff2ed729e6ac',
    binary: '550d3e66540dc99b2344633fab65132e4546aad5b3dde4f687db672c611a4a3e',
  },
  'darwin-arm64': {
    file: 'mihomo-darwin-arm64-go122-v1.19.35.gz',
    archive: '01db91d0727da71f1b99dec4601307e4897f36b73c36c64717865ff04f824798',
    binary: '24601096e9fbee0c4917c5deb78b998c255308bce107727f65f7f92034e8e071',
  },
  'linux-x64': {
    file: 'mihomo-linux-amd64-v2-v1.19.35.gz',
    archive: '26a8e371e4332edf8e1800e884ed26cadd91e1851c3b992bd189781e9edafc02',
    binary: 'ab320356310bc646eb157cb0ad6e1778c7d3e7de3451d0e320ccf8f98e9d5031',
  },
  'linux-ia32': {
    file: 'mihomo-linux-386-v1.19.35.gz',
    archive: '139ca52dd4514cbe27e49643885005e82058e9a52ec966d71ee4bf971a901423',
    binary: 'e62b9f17125d10693a7f66164700be665ae0195a78a077a1fe36cf6dde153f41',
  },
  'linux-arm64': {
    file: 'mihomo-linux-arm64-v1.19.35.gz',
    archive: 'c905e5b269be631c0b0335ea23e26693d168f01ffc6bedcd818f6e7fa86fcf94',
    binary: '482a2c247334e892356598d956d492067d100cc7cc874145b0e0c96e4529db13',
  },
  'linux-arm': {
    file: 'mihomo-linux-armv7-v1.19.35.gz',
    archive: 'd25c93042cbb908e84b48a02eb048fd134954d275b79fbe60d1da726614c8a68',
    binary: 'a1b30e5c4c5fb9107e091ce0b236a99ef41b7d7fb8ae9b9cf0dee7cc81624f73',
  },
  'linux-riscv64': {
    file: 'mihomo-linux-riscv64-v1.19.35.gz',
    archive: 'f74ab5c0cff22580fd1f2cbf50420261cc624b290d41fde659eec0b79a1bc40c',
    binary: 'c2c90dbb0786d09e19ff23a0e23abc3b7ecd09b7b96a78d60b59ec6d72824362',
  },
  'linux-loong64': {
    file: 'mihomo-linux-loong64-abi2-v1.19.35.gz',
    archive: '2a24a924aab21c619ea53bd9bdbadd568f5c847f75c4636a57140d0e4db97a22',
    binary: '680ad7446046e5532fcad7fe3edd12ae55d1046f593b9cc8a1b1783d9dd1b020',
  },
}

const sha256 = (data) => createHash('sha256').update(data).digest('hex')

export async function prepareStableCore(
  dir,
  target,
  platform,
  download,
  force = false,
) {
  const asset = stableAssets[platform]
  const windows = platform.startsWith('win32-')
  const suffix = '-' + stableVersion + (windows ? '.zip' : '.gz')
  if (!asset?.file.endsWith(suffix))
    throw new Error('No verified stable core for ' + platform)
  const dest = path.join(
    dir,
    'verge-mihomo-' + target + (windows ? '.exe' : ''),
  )
  const cached = force ? null : await fs.readFile(dest).catch(() => null)
  if (cached && sha256(cached) === asset.binary) {
    if (!windows) await fs.chmod(dest, 0o755)
    return
  }

  await fs.mkdir(dir, { recursive: true })
  const staging = await fs.mkdtemp(path.join(dir, '.mihomo-'))
  try {
    const archive = path.join(staging, asset.file)
    const url =
      'https://github.com/MetaCubeX/mihomo/releases/download/' +
      stableVersion +
      '/' +
      asset.file
    await download(url, archive)
    const bytes = await fs.readFile(archive)
    if (sha256(bytes) !== asset.archive)
      throw new Error('Mihomo archive SHA-256 mismatch')
    const binary = windows
      ? new AdmZip(bytes).readFile(asset.file.slice(0, -suffix.length) + '.exe')
      : gunzipSync(bytes)
    if (!binary || sha256(binary) !== asset.binary)
      throw new Error('Mihomo binary SHA-256 mismatch')
    const staged = path.join(staging, 'core')
    await fs.writeFile(staged, binary, { mode: 0o755 })
    await fs.rename(staged, dest)
  } finally {
    await fs.rm(staging, { recursive: true, force: true })
  }
}

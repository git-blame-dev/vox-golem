// @vitest-environment jsdom
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { DEFAULT_UI_THEME, UI_THEMES, readUiTheme } from './theme'

const styles = Object.fromEntries(readdirSync('src', { recursive: true, encoding: 'utf8' }).filter(file => file.endsWith('.css'))
  .map(file => [file, readFileSync('src/' + file, 'utf8')])) as Record<string, string>
const themePath = join('ui', 'theme.css')
const clean = (css: string) => css.replace(/\/\*[\s\S]*?\*\//g, '')
const references = (css: string) => Array.from(css.matchAll(/var\(\s*(--[\w-]+)/g), match => match[1]!)
const blocks = new Map<string, Map<string, string>>()

// Inspect the flat theme source before CSSOM discards duplicate declarations.
for (const match of clean(styles[themePath]!).matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
  const selector = match[1]!.trim()
  const name = selector === '.shell' ? 'shared' : selector.match(/data-ui-theme=['"]([\w-]+)['"]/)?.[1]
  if (!name || blocks.has(name)) throw new Error(`Unexpected or repeated theme block: ${selector}`)
  const tokens = new Map<string, string>()
  for (const [, key, value] of match[2]!.matchAll(/(--[\w-]+)\s*:\s*([^;]+)/g)) {
    if (tokens.has(key!)) throw new Error(`${name} repeats ${key}`)
    tokens.set(key!, value!.trim())
  }
  blocks.set(name, tokens)
}

it('registers each CSS palette exactly once and uses the frontend default at startup', () => {
  expect([...blocks.keys()].sort()).toEqual(['shared', ...UI_THEMES.map(t => t.value)].sort())
  expect(clean(styles[themePath]!).trimStart()).toMatch(new RegExp(`^:root,\\s*\\.shell\\[data-ui-theme='${DEFAULT_UI_THEME}'\\]`))
  for (const { value } of UI_THEMES) expect(readUiTheme(value)).toBe(value)
})

const components = Object.entries(styles).filter(([path]) => path !== themePath)
it('reports unused theme roles for review', () => {
  const used = new Set(Object.values(styles).flatMap(css => references(clean(css))))
  const unused = [...blocks.values()].flatMap(tokens => [...tokens.keys()].filter(key => !used.has(key)))
  if (unused.length) console.warn('Unused theme roles', [...new Set(unused)])
})

const voicePath = join('components', 'AndroidVoiceControls.css')
const legacyBackdrop = /\.speech-prompt-dialog::backdrop\s*\{\s*background:\s*var\(--overlay-bg,\s*rgba\(0, 0, 0, 0\.6\)\);\s*\}/
it('dims speech dialogs even when ::backdrop cannot inherit custom properties', () => {
  expect(clean(styles[voicePath]!)).toMatch(legacyBackdrop)
})

it.each(components)('%s keeps literal colors in the theme', (file, css) => {
  const source = file === voicePath ? clean(css).replace(legacyBackdrop, '') : clean(css)
  const probe = document.createElement('span').style
  for (const [, value] of source.matchAll(/:\s*([^;{}]+)(?=[;}])/g)) {
    expect(value).not.toMatch(/#[\da-f]{3,8}\b|\b(?:rgba?|hsla?|hwb|oklch|oklab|lab|lch|color)\(/i)
    // Recognize CSS named colors in shorthands without maintaining a color list.
    for (const word of value!.split(/[\s,()]+/)) {
      if (!/^[a-z]+$/i.test(word) || /^(transparent|currentcolor|canvas|canvastext|buttontext|highlight|inherit|initial|unset|revert)$/i.test(word)) continue
      probe.color = ''
      probe.color = word
      if (probe.color) throw new Error(`Literal color: ${word}`)
    }
  }
})

function luminance(hex: string) {
  expect(hex).toMatch(/^#[\da-f]{6}$/i)
  const channel = (offset: number) => {
    const c = parseInt(hex.slice(offset, offset + 2), 16) / 255
    return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4
  }
  return 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
}

describe.each(UI_THEMES)('$label theme', ({ value }) => {
  const palette = blocks.get(value)!
  const tokens = new Map([...palette, ...blocks.get('shared')!])
  function resolve(key: string, path: string[] = []): string {
    if (path.includes(key)) throw new Error([...path, key].join(' -> '))
    const raw = tokens.get(key)
    if (!raw) throw new Error(`Undefined token ${key} in ${path.join(' -> ')}`)
    const result = raw.replace(/var\(\s*(--[\w-]+)\s*\)/g, (_, ref) => resolve(ref, [...path, key]))
    if (result.includes('var(')) throw new Error(`Use direct token references in ${key}`)
    return result
  }

  it('has matching roles, valid aliases and defined stylesheet references', () => {
    expect(new Set(palette.keys())).toEqual(new Set(blocks.get(DEFAULT_UI_THEME)!.keys()))
    expect(tokens.size).toBe(palette.size + blocks.get('shared')!.size)
    for (const key of tokens.keys()) resolve(key)
    // Layout variables are component-local. Composer height comes from ResizeObserver.
    for (const [file, source] of components) {
      const css = clean(source)
      const local = new Set(Array.from(css.matchAll(/(--[\w-]+)\s*:/g), m => m[1]))
      for (const key of local) expect(tokens.has(key!), file).toBe(false)
      for (const key of new Set(references(css))) {
        if (key === '--composer-height' || local.has(key)) continue
        expect(tokens.has(key), `${file} references ${key}`).toBe(true)
      }
    }
  })

  it.each([
    ['text-primary', 'shell-bg', 4.5], ['text-muted', 'surface-pill', 4.5],
    ['message-text', 'message-user-bg', 4.5], ['accent-primary-text', 'accent-primary', 4.5],
    ['on-warning', 'warning-bg', 4.5], ['on-danger', 'danger-bg', 4.5],
    ['on-info', 'info-bg', 4.5], ['selection-text', 'selection-bg', 4.5],
    ['on-success', 'success-bg', 4.5], ['on-success', 'success-flash', 4.5],
    ['link', 'shell-bg', 4.5], ['focus-ring', 'shell-bg', 3],
    ['input-boundary', 'surface-input', 3],
  ] as const)('checks contrast of %s against %s', (foreground, background, minimum) => {
    const a = luminance(resolve('--' + foreground))
    const b = luminance(resolve('--' + background))
    expect((Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05)).toBeGreaterThanOrEqual(minimum)
  })
})

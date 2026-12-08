import { useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { Button, SettingRow, SettingSection } from '../ui/controls'
import { isRecord } from '../lib/wire'

interface FileSettings {
  selected: boolean
  agentsFound: boolean
  recoveryPending: boolean
}

function parseSettings(value: unknown): FileSettings {
  if (!isRecord(value) || typeof value['selected'] !== 'boolean' ||
    typeof value['agentsFound'] !== 'boolean' || typeof value['recoveryPending'] !== 'boolean') {
    throw new Error('Invalid local file settings')
  }
  return { selected: value['selected'], agentsFound: value['agentsFound'], recoveryPending: value['recoveryPending'] }
}

export function LocalFileSettings() {
  const [settings, setSettings] = useState<FileSettings>()
  const [pending, setPending] = useState(false)
  const [error, setError] = useState(false)

  useEffect(() => {
    let current = true
    void invoke<unknown>('local_file_settings').then(parseSettings).then((result) => {
      if (current) setSettings(result)
    }).catch(() => { if (current) setError(true) })
    return () => { current = false }
  }, [])

  async function update(command: string, args?: Record<string, unknown>) {
    setPending(true)
    setError(false)
    try {
      setSettings(parseSettings(await invoke<unknown>(command, args)))
    } catch {
      setError(true)
    } finally {
      setPending(false)
    }
  }

  return <SettingSection title="Folder access" description="Approve a folder such as Notes. VoxGolem reads and edits files there when asked and sends the excerpts it reads to your Custom model.">
    <Button disabled={pending} onClick={() => void update('pick_local_folder')}>
      {settings?.selected ? 'Change approved folder' : 'Choose folder'}
    </Button>
    {settings?.selected ? <Button disabled={pending} onClick={() => void update('local_file_settings', { clear: true })}>Remove Assistant access</Button> : null}
    {settings?.recoveryPending ? <Button disabled={pending} onClick={() => void update('local_file_settings', { exportRecovery: true })}>Export original after interrupted edit</Button> : null}
    {settings?.selected ? <SettingRow title="AGENTS.md" description={settings.agentsFound ? 'Found in the approved folder. VoxGolem uses its Personal notes section for shortcuts.' : 'Add AGENTS.md to this folder to enable shortcuts, or name a file in your request.'} /> : null}
    {error ? <p role="status">Could not update local file settings. Choose a local folder with read and write access.</p> : null}
  </SettingSection>
}

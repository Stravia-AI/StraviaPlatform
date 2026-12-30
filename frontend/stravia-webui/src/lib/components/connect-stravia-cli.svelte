<script lang="ts">
import ClipboardCopyIcon from '@lucide/svelte/icons/clipboard-copy'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import { isTauri } from '#lib/admin-client.js'
import { openExternalUrl } from '#lib/open-external.js'
import * as m from '#lib/paraglide/messages.js'
import ConnectControlRow from './connect-control-row.svelte'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import TechnicalValue from './technical-value.svelte'
import * as Alert from './ui/alert/index.js'
import { Button } from './ui/button/index.js'
import * as Select from './ui/select/index.js'

interface Props {
  host: string
  projectId: string
  onCopy: (value: string, trigger: HTMLElement) => Promise<void>
}

let { host, projectId, onCopy }: Props = $props()

const platforms = [
  { label: 'Linux GNU · x64', suffix: 'linux-x86_64-gnu.tar.gz', os: 'linux' },
  { label: 'Linux GNU · ARM64', suffix: 'linux-aarch64-gnu.tar.gz', os: 'linux' },
  { label: 'macOS · x64', suffix: 'darwin-x86_64.tar.gz', os: 'mac' },
  { label: 'macOS · ARM64', suffix: 'darwin-aarch64.tar.gz', os: 'mac' },
  { label: 'Windows · x64', suffix: 'windows-x86_64.zip', os: 'windows' },
  { label: 'Windows · ARM64', suffix: 'windows-aarch64.zip', os: 'windows' },
]
let selected = $state(platforms[0].suffix)
const platform = $derived(platforms.find(({ suffix }) => suffix === selected) ?? platforms[0])
const checksum = $derived(
  platform.os === 'windows' ? 'Get-FileHash' : platform.os === 'mac' ? 'shasum -a 256' : 'sha256sum',
)
const releases = 'https://github.com/Stravia-AI/StraviaPlatform/releases'
const install = `mkdir -p "$HOME/.local/bin"
install -m 755 stravia "$HOME/.local/bin/stravia"
export PATH="$HOME/.local/bin:$PATH"`

const copyInstructions: MouseEventHandler<HTMLElement> = ({ currentTarget }) =>
  void onCopy(m.connect_stravia_agent(), currentTarget)

async function openReleases() {
  try {
    await openExternalUrl(releases)
  } catch {
    toast.error(m.allowances_verification_open_failed(), { description: releases })
  }
}
</script>

<div class="flex min-w-0 flex-col gap-5 text-sm leading-relaxed wrap-anywhere">
  <p>{m.connect_stravia_intro()}</p>
  <Alert.Root variant="warning" role="note">
    <Alert.Title>{m.connect_stravia_before_login()}</Alert.Title>
    <Alert.Description>
      <ul class="flex list-disc flex-col gap-1 ps-5">
        <li>{m.connect_stravia_permissions()}</li>
        <li>{m.connect_stravia_directory()}</li>
        <li>{m.connect_stravia_http()}</li>
      </ul>
    </Alert.Description>
  </Alert.Root>
  <div class="grid min-w-0 gap-6 @min-[56rem]/route-page:grid-cols-2">
    <div class="flex min-w-0 flex-col gap-5">
      <SettingsSection id="stravia-install" title={m.connect_stravia_install()}>
        <ConnectControlRow label={m.connect_stravia_platform()} labelFor="stravia-platform">
          {#snippet headerAction()}
            <Button size="sm" variant="link" onclick={openReleases}>GitHub Releases</Button>
          {/snippet}
          <Select.Root type="single" bind:value={selected} allowDeselect={false}>
            <Select.Trigger id="stravia-platform" class="w-full">{platform.label}</Select.Trigger>
            <Select.Content>
              <Select.Group>
                {#each platforms as item (item.suffix)}
                  <Select.Item value={item.suffix} label={item.label}>{item.label}</Select.Item>
                {/each}
              </Select.Group>
            </Select.Content>
          </Select.Root>
        </ConnectControlRow>
        <div class="flex flex-col gap-2 px-4">
          <code>{`stravia-cli-v<VERSION>-${platform.suffix}`}</code>
          <p>{m.connect_stravia_download({ checksum })}</p>
          {#if platform.os === 'windows'}
            <p>{m.connect_stravia_windows()}</p>
          {:else}
            <p>{m.connect_stravia_unix()}</p>
            <pre class="route-code-plane">{install}</pre>
            {#if platform.os === 'mac'}<p>{m.connect_stravia_macos()}</p>{/if}
          {/if}
          <TechnicalValue value="stravia --version" wrap copyable />
          <TechnicalValue value="stravia --help" wrap copyable />
        </div>
      </SettingsSection>
      <SettingsSection id="stravia-login" title={m.connect_stravia_login()}>
        <div class="flex flex-col gap-2 px-4 pt-3">
          <p>{m.connect_stravia_approval()}</p>
          <TechnicalValue value={`stravia login --instance ${host}`} wrap copyable />
          {#if !isTauri}
            <p>{m.connect_stravia_browser()}</p>
            <TechnicalValue value={`stravia login --device --instance ${host}`} wrap copyable />
            <p>{m.connect_stravia_device()}</p>
            <TechnicalValue value="stravia login" wrap copyable />
          {/if}
          <p>{m.connect_stravia_desktop()}</p>
        </div>
      </SettingsSection>
    </div>
    <div class="flex min-w-0 flex-col gap-5">
      <SettingsSection id="stravia-verify" title={m.connect_stravia_verify()}>
        <div class="flex flex-col gap-2 px-4 pt-3">
          <p>{m.connect_stravia_status({ projectId })}</p>
          <TechnicalValue value="stravia status" wrap copyable />
          <p>{m.connect_stravia_discover()}</p>
          <TechnicalValue value="stravia tools list --json" wrap copyable />
          <TechnicalValue value="stravia tools describe StraviaRead" wrap copyable />
        </div>
      </SettingsSection>
      <SettingsSection id="stravia-agent" title={m.connect_stravia_agent_title()}>
        <div class="flex flex-col items-start gap-3 px-4 pt-3">
          <p>{m.connect_stravia_agent()}</p>
          <Button onclick={copyInstructions}>
            <ClipboardCopyIcon data-icon="inline-start" />{m.connect_stravia_copy()}
          </Button>
        </div>
      </SettingsSection>
      <Alert.Root role="note">
        <details>
          <summary class="cursor-pointer font-medium">{m.connect_stravia_migration()}</summary>
          <Alert.Description>
            <p>{m.connect_stravia_mcp()}</p>
            <p>{m.connect_stravia_upload()}</p>
          </Alert.Description>
        </details>
      </Alert.Root>
    </div>
  </div>
</div>

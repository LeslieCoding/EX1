import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

interface ProxyNode {
  name: string
  server: string
  port: number
  protocol: string
  delay: number | null
}

interface Subscription {
  id: string
  name: string
  url: string
  nodes: ProxyNode[]
}

interface UpdateInfo {
  current: string
  latest: string
  notes: string
  url: string
  available: boolean
}

interface CoreUpdateResult {
  status: 'latest' | 'updated' | 'partial' | 'error'
  xray: string
  mihomo: string
  updated: string[]
  errors: string[]
}

type CorePreference = 'auto' | 'xray' | 'mihomo'
type CoreKind = 'xray' | 'mihomo'
type SelectionStrategy = 'latency' | 'stable' | 'quality' | 'adaptive'
type CoreActivationPolicy = 'immediate' | 'idle' | 'manual'

interface QualityScore {
  total: number | null
  confidence: number
  success_rate: number | null
  latency_p50_ms: number | null
  latency_p95_ms: number | null
  jitter_ms: number | null
  throughput_mbps: number | null
  stability: number | null
  samples: number
}

interface DiagnosticsSnapshot {
  connection_state: string
  reason: string | null
  last_switch_reason: string | null
  last_check_at: number | null
  consecutive_failures: number
  recovery_attempts: number
  current_node_id: string | null
  strategy: SelectionStrategy
  quality: QualityScore | null
  latency_trend: number[]
  connection_since: number | null
  core_cpu_seconds: number | null
  core_rss_bytes: number | null
  core_throughput_mbps: number | null
  active_transfer: boolean
  subscription_revision: number
}

interface RefreshProgress {
  completed: number
  total: number
}

interface AppState {
  subscriptions: Subscription[]
  current_subscription: string | null
  current_node: string | null
  auto_select: boolean
  proxy_enabled: boolean
  system_proxy_enabled: boolean
  system_proxy_address: string | null
  auto_start: boolean
  silent_start: boolean
  tun_enabled: boolean
  proxy_port: number
  update_interval_min: number
  auto_update: boolean
  core_preference: CorePreference
  selection_strategy: SelectionStrategy
  core_activation_policy: CoreActivationPolicy
  diagnostics: DiagnosticsSnapshot | null
  active_core: CoreKind | null
  update: UpdateInfo | null
  running: boolean
  refreshing: boolean
  refresh_progress: RefreshProgress | null
  xray_core_version: string
  mihomo_core_version: string
  last_error: string | null
}

type CommandArgs = Record<string, unknown>

function byId<T extends HTMLElement>(id: string): T {
  const element = document.getElementById(id)
  if (!element) throw new Error(`Missing element: ${id}`)
  return element as T
}

const elements = {
  appStatus: byId<HTMLDivElement>('app-status'),
  appStatusText: byId<HTMLSpanElement>('app-status-text'),
  subscriptionSummary: byId<HTMLSpanElement>('subscription-summary'),
  subscriptionCount: byId<HTMLSpanElement>('subscription-count'),
  subscriptionList: byId<HTMLDivElement>('subscription-list'),
  nodeList: byId<HTMLDivElement>('node-list'),
  nodeListSummary: byId<HTMLSpanElement>('node-list-summary'),
  nodeCount: byId<HTMLSpanElement>('node-count'),
  nodesSubtitle: byId<HTMLParagraphElement>('nodes-subtitle'),
  currentNodeName: byId<HTMLHeadingElement>('current-node-name'),
  currentNodeIndicator: byId<HTMLSpanElement>('current-node-indicator'),
  currentSubscriptionName: byId<HTMLSpanElement>('current-subscription-name'),
  connectionBadge: byId<HTMLSpanElement>('connection-badge'),
  proxyToggle: byId<HTMLButtonElement>('proxy-toggle'),
  proxyToggleLabel: byId<HTMLSpanElement>('proxy-toggle-label'),
  proxyHint: byId<HTMLParagraphElement>('proxy-hint'),
  autoSelectToggle: byId<HTMLInputElement>('auto-select-toggle'),
  autoStartToggle: byId<HTMLInputElement>('auto-start-toggle'),
  silentStartToggle: byId<HTMLInputElement>('silent-start-toggle'),
  tunToggle: byId<HTMLInputElement>('tun-toggle'),
  coreSelect: byId<HTMLSelectElement>('core-select'),
  strategySelect: byId<HTMLSelectElement>('strategy-select'),
  activationPolicySelect: byId<HTMLSelectElement>('activation-policy-select'),
  coreStatus: byId<HTMLElement>('core-status'),
  diagnosticsSummary: byId<HTMLSpanElement>('diagnostics-summary'),
  diagState: byId<HTMLElement>('diag-state'),
  diagReason: byId<HTMLElement>('diag-reason'),
  diagSwitch: byId<HTMLElement>('diag-switch'),
  diagNodeId: byId<HTMLElement>('diag-node-id'),
  diagScore: byId<HTMLElement>('diag-score'),
  diagConfidence: byId<HTMLElement>('diag-confidence'),
  diagSuccess: byId<HTMLElement>('diag-success'),
  diagLatency: byId<HTMLElement>('diag-latency'),
  diagJitter: byId<HTMLElement>('diag-jitter'),
  diagFailures: byId<HTMLElement>('diag-failures'),
  diagChecked: byId<HTMLElement>('diag-checked'),
  diagTrend: byId<HTMLElement>('diag-trend'),
  diagDuration: byId<HTMLElement>('diag-duration'),
  diagResource: byId<HTMLElement>('diag-resource'),
  diagThroughput: byId<HTMLElement>('diag-throughput'),
  diagRevision: byId<HTMLElement>('diag-revision'),
  diagExport: byId<HTMLButtonElement>('diag-export'),
  proxyPort: byId<HTMLInputElement>('proxy-port'),
  updateInterval: byId<HTMLSelectElement>('update-interval'),
  autoUpdateToggle: byId<HTMLInputElement>('auto-update-toggle'),
  checkCoreUpdate: byId<HTMLButtonElement>('check-core-update'),
  checkCoreUpdateLabel: byId<HTMLSpanElement>('check-core-update-label'),
  checkUpdate: byId<HTMLButtonElement>('check-update'),
  checkUpdateLabel: byId<HTMLSpanElement>('check-update-label'),
  autoLockNote: byId<HTMLDivElement>('auto-lock-note'),
  addSubscription: byId<HTMLButtonElement>('add-subscription'),
  updateAll: byId<HTMLButtonElement>('update-all'),
  updateAllLabel: byId<HTMLSpanElement>('update-all-label'),
  refreshBest: byId<HTMLButtonElement>('refresh-best'),
  refreshBestLabel: byId<HTMLSpanElement>('refresh-best-label'),
  errorBanner: byId<HTMLDivElement>('error-banner'),
  errorTitle: byId<HTMLElement>('error-title'),
  errorMessage: byId<HTMLSpanElement>('error-message'),
  errorRetry: byId<HTMLButtonElement>('error-retry'),
  errorClose: byId<HTMLButtonElement>('error-close'),
  toast: byId<HTMLDivElement>('toast'),
  toastMessage: byId<HTMLSpanElement>('toast-message'),
  addDialog: byId<HTMLDialogElement>('add-dialog'),
  addForm: byId<HTMLFormElement>('add-subscription-form'),
  addName: byId<HTMLInputElement>('subscription-name'),
  addUrl: byId<HTMLInputElement>('subscription-url'),
  addFormError: byId<HTMLDivElement>('add-form-error'),
  confirmAdd: byId<HTMLButtonElement>('confirm-add'),
  confirmAddLabel: byId<HTMLSpanElement>('confirm-add-label'),
  editDialog: byId<HTMLDialogElement>('edit-dialog'),
  editForm: byId<HTMLFormElement>('edit-subscription-form'),
  editName: byId<HTMLInputElement>('edit-subscription-name'),
  editUrl: byId<HTMLInputElement>('edit-subscription-url'),
  editFormError: byId<HTMLDivElement>('edit-form-error'),
  confirmEdit: byId<HTMLButtonElement>('confirm-edit'),
  confirmEditLabel: byId<HTMLSpanElement>('confirm-edit-label'),
  deleteDialog: byId<HTMLDialogElement>('delete-dialog'),
  deleteSubscriptionName: byId<HTMLElement>('delete-subscription-name'),
  confirmDelete: byId<HTMLButtonElement>('confirm-delete'),
  confirmDeleteLabel: byId<HTMLSpanElement>('confirm-delete-label'),
}

let appState: AppState | null = null
let initialLoading = true
let stateLoading = false
let stateRequestId = 0
let busy: string | null = null
let pendingAutoSelect: boolean | null = null
let localError: string | null = null
let localErrorTitle = '操作未完成'
let dismissedBackendError: string | null = null
let pendingDeleteId: string | null = null
let pendingEditId: string | null = null
let toastTimer: number | undefined

function currentSubscription(): Subscription | null {
  if (!appState?.current_subscription) return null
  return appState.subscriptions.find(({ id }) => id === appState?.current_subscription) ?? null
}

function currentNodes(): ProxyNode[] {
  return currentSubscription()?.nodes ?? []
}

function canInteract(): boolean {
  return !initialLoading && appState !== null && busy === null
}

function createIcon(symbol: string): SVGSVGElement {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('class', 'icon')
  svg.setAttribute('aria-hidden', 'true')
  const use = document.createElementNS('http://www.w3.org/2000/svg', 'use')
  use.setAttribute('href', `#${symbol}`)
  svg.append(use)
  return svg
}

function createButton(label: string, action: string, className = 'icon-button small'): HTMLButtonElement {
  const button = document.createElement('button')
  button.type = 'button'
  button.className = className
  button.dataset.action = action
  button.textContent = label
  return button
}

function formatError(error: unknown): string {
  if (typeof error === 'string') return error
  if (error instanceof Error) return error.message
  if (typeof error === 'object' && error !== null && 'message' in error) {
    return String((error as { message: unknown }).message)
  }
  return String(error || '未知错误，请稍后重试')
}

function showToast(message: string): void {
  window.clearTimeout(toastTimer)
  elements.toastMessage.textContent = message
  elements.toast.hidden = false
  toastTimer = window.setTimeout(() => {
    elements.toast.hidden = true
  }, 3200)
}

function showError(message: string, title = '操作未完成'): void {
  localError = message
  localErrorTitle = title
  renderError()
}

function renderError(): void {
  const backendError = appState?.last_error ?? null
  const showBackendError = backendError !== null && backendError !== dismissedBackendError
  const message = localError ?? (showBackendError ? backendError : null)
  elements.errorBanner.hidden = message === null
  if (message === null) return
  elements.errorTitle.textContent = localError ? localErrorTitle : '后端运行提示'
  elements.errorMessage.textContent = message
  elements.errorRetry.textContent = appState === null ? '重新加载' : '刷新状态'
  elements.errorRetry.disabled = stateLoading || busy !== null
}

function applyState(nextState: AppState): void {
  if (nextState.last_error !== appState?.last_error) dismissedBackendError = null
  appState = nextState
  initialLoading = false
  localError = null
  render()
}

async function loadState(silent = false): Promise<void> {
  if (stateLoading || busy !== null) return
  const requestId = ++stateRequestId
  stateLoading = true
  if (!silent && appState === null) initialLoading = true
  render()
  try {
    const nextState = await invoke<AppState>('get_state')
    if (requestId === stateRequestId) applyState(nextState)
  } catch (error) {
    if (requestId === stateRequestId) {
      initialLoading = false
      showError(formatError(error), '无法读取应用状态')
    }
  } finally {
    stateLoading = false
    if (requestId === stateRequestId) render()
  }
}

async function runCommand(
  operation: string,
  command: string,
  args?: CommandArgs,
  successMessage?: string,
): Promise<AppState | null> {
  if (busy !== null) return null
  busy = operation
  localError = null
  stateRequestId += 1
  stateLoading = false
  if (operation === 'add') setAddFormError(null)
  if (operation === 'edit') setEditFormError(null)
  render()
  try {
    const nextState = args === undefined
      ? await invoke<AppState>(command)
      : await invoke<AppState>(command, args)
    applyState(nextState)
    if (successMessage) {
      showToast(nextState.last_error ? '操作未完全成功，请查看错误提示' : successMessage)
    }
    return nextState
  } catch (error) {
    const message = formatError(error)
    showError(message)
    if (operation === 'add') setAddFormError(message)
    if (operation === 'edit') setEditFormError(message)
    return null
  } finally {
    busy = null
    render()
  }
}

function createSkeleton(count: number): DocumentFragment {
  const fragment = document.createDocumentFragment()
  const list = document.createElement('div')
  list.className = 'skeleton-list'
  list.setAttribute('aria-label', '正在加载')
  for (let index = 0; index < count; index += 1) {
    const row = document.createElement('div')
    row.className = 'skeleton-row'
    const circle = document.createElement('span')
    circle.className = 'skeleton-circle'
    const lines = document.createElement('div')
    lines.className = 'skeleton-lines'
    const line = document.createElement('span')
    line.className = 'skeleton-line'
    const shortLine = document.createElement('span')
    shortLine.className = 'skeleton-line short'
    lines.append(line, shortLine)
    row.append(circle, lines)
    list.append(row)
  }
  fragment.append(list)
  return fragment
}

function createEmptyState(
  title: string,
  description: string,
  options: { compact?: boolean; action?: string; actionLabel?: string; icon?: string } = {},
): HTMLDivElement {
  const empty = document.createElement('div')
  empty.className = `empty-state${options.compact ? ' compact' : ''}`
  const illustration = document.createElement('div')
  illustration.className = 'empty-illustration'
  illustration.append(createIcon(options.icon ?? 'i-nodes'))
  const heading = document.createElement('strong')
  heading.textContent = title
  const copy = document.createElement('p')
  copy.textContent = description
  empty.append(illustration, heading, copy)
  if (options.action && options.actionLabel) {
    const button = createButton(options.actionLabel, options.action, 'button secondary')
    button.disabled = !canInteract()
    empty.append(button)
  }
  return empty
}

function coreStatusLabel(state: AppState | null): string {
  if (state === null) return '—'
  const preference = state.core_preference ?? 'auto'
  if (!state.running) {
    return preference === 'auto' ? '未运行 · 自动' : preference === 'xray' ? '未运行 · Xray' : '未运行 · Mihomo'
  }
  if (state.tun_enabled) return 'Mihomo（TUN）'
  if (state.active_core === 'mihomo') {
    return preference === 'mihomo' ? 'Mihomo（固定）' : 'Mihomo（自动）'
  }
  if (state.active_core === 'xray') {
    return preference === 'xray' ? 'Xray（固定）' : 'Xray（自动）'
  }
  return 'Mihomo（自动）'
}

function activeCoreShortName(state: AppState): string {
  return state.active_core === 'xray' ? 'Xray' : 'Mihomo'
}

function renderStatus(): void {
  elements.appStatus.className = 'status-pill'
  if (initialLoading) {
    elements.appStatus.classList.add('is-loading')
    elements.appStatusText.textContent = '连接中'
  } else if (appState === null) {
    elements.appStatus.classList.add('is-error')
    elements.appStatusText.textContent = '连接失败'
  } else if (appState.running) {
    elements.appStatus.classList.add('is-running')
    elements.appStatusText.textContent = `核心运行中 · ${activeCoreShortName(appState)}`
  } else {
    elements.appStatusText.textContent = '核心未运行'
  }

  const subscriptions = appState?.subscriptions ?? []
  const nodeTotal = subscriptions.reduce((total, subscription) => total + subscription.nodes.length, 0)
  elements.subscriptionSummary.textContent = appState === null
    ? '正在读取配置'
    : `${subscriptions.length} 个订阅 · ${nodeTotal} 个节点`
  elements.subscriptionCount.textContent = `${subscriptions.length} 个`
}

function renderConnection(): void {
  const state = appState
  const subscription = currentSubscription()
  const nodes = currentNodes()
  const isProxyBusy = busy === 'proxy'

  elements.currentNodeName.textContent = initialLoading
    ? '正在读取…'
    : state?.current_node ?? (state?.auto_select ? '等待自动选择' : '未选择节点')
  elements.currentNodeName.title = state?.current_node ?? ''
  elements.currentSubscriptionName.textContent = subscription?.name ?? '未选择订阅'
  elements.currentSubscriptionName.title = subscription?.name ?? ''
  const systemProxyEnabled = state?.system_proxy_enabled ?? false
  elements.currentNodeIndicator.classList.toggle('is-active', Boolean(systemProxyEnabled || state?.running))
  elements.connectionBadge.classList.toggle('is-active', Boolean(systemProxyEnabled || state?.running))
  elements.connectionBadge.textContent = systemProxyEnabled
    ? '系统代理已开启'
    : state?.running ? '核心运行中 · 系统代理关闭' : '未连接'

  elements.proxyToggle.disabled = !canInteract()
  elements.proxyToggle.classList.toggle('is-stop', systemProxyEnabled)
  elements.proxyToggle.classList.toggle('is-loading', isProxyBusy)
  elements.proxyToggleLabel.textContent = isProxyBusy
    ? systemProxyEnabled ? '正在关闭…' : '正在开启…'
    : systemProxyEnabled ? '关闭系统代理' : '开启系统代理'
  elements.proxyHint.textContent = !systemProxyEnabled && subscription === null
    ? '请先添加并选择订阅'
    : !systemProxyEnabled && nodes.length === 0
      ? '请先更新订阅以获取节点'
      : state?.tun_enabled
        ? 'TUN 全局模式已启用，系统流量由 EX1 接管'
        : systemProxyEnabled
          ? `系统代理已开启 · ${state?.system_proxy_address ?? `127.0.0.1:${state?.proxy_port ?? 10808}`}`
          : '系统代理当前已关闭；核心状态与开关均按系统真实状态显示'

  elements.coreStatus.textContent = coreStatusLabel(state)
  elements.coreStatus.classList.toggle('is-active', Boolean(state?.running))
  elements.coreSelect.value = state?.core_preference ?? 'auto'
  elements.coreSelect.disabled = !canInteract()
  elements.strategySelect.value = state?.selection_strategy ?? 'latency'
  elements.strategySelect.disabled = !canInteract()
  elements.activationPolicySelect.value = state?.core_activation_policy ?? 'immediate'
  elements.activationPolicySelect.disabled = !canInteract()

  elements.autoSelectToggle.checked = pendingAutoSelect ?? state?.auto_select ?? false
  elements.autoSelectToggle.disabled = !canInteract() || pendingAutoSelect !== null
  elements.autoStartToggle.checked = state?.auto_start ?? false
  elements.autoStartToggle.disabled = !canInteract()
  elements.silentStartToggle.checked = state?.silent_start ?? false
  elements.silentStartToggle.disabled = !canInteract()
  elements.tunToggle.checked = state?.tun_enabled ?? false
  elements.tunToggle.disabled = !canInteract()
  const proxyPort = String(state?.proxy_port ?? 10808)
  if (document.activeElement !== elements.proxyPort) {
    elements.proxyPort.value = proxyPort
  }
  elements.proxyPort.disabled = !canInteract()
  elements.updateInterval.value = String(state?.update_interval_min ?? 15)
  elements.updateInterval.disabled = !canInteract()
  elements.autoUpdateToggle.checked = state?.auto_update ?? false
  elements.autoUpdateToggle.disabled = !canInteract()

  const coreUpdating = busy === 'core-update'
  elements.checkCoreUpdate.disabled = !canInteract() && !coreUpdating
  elements.checkCoreUpdate.classList.toggle('is-busy', coreUpdating)
  elements.checkCoreUpdateLabel.textContent = coreUpdating ? '取消核心更新' : '核心更新'
  elements.checkCoreUpdate.title = state
    ? `当前核心：Xray ${state.xray_core_version} / Mihomo ${state.mihomo_core_version}`
    : '检查并更新 Xray / Mihomo 官方核心'

  const update = state?.update ?? null
  const checking = busy === 'update-check'
  const installing = busy === 'update-install'
  elements.checkUpdate.disabled = !canInteract() || checking || installing
  elements.checkUpdate.classList.toggle('is-ready', Boolean(update?.available))
  elements.checkUpdate.classList.toggle('is-busy', checking || installing)
  elements.checkUpdateLabel.textContent = installing
    ? '正在更新…'
    : checking
      ? '检查中…'
      : update?.available
        ? `更新到 v${update.latest}`
        : update
          ? `已是最新 v${update.current}`
          : '检查更新'
  elements.checkUpdate.title = update?.available
    ? update.notes || `发现新版本 v${update.latest}`
    : update
      ? `当前版本 v${update.current}`
      : '检查是否有新版本'
}

function renderSubscriptions(): void {
  const list = elements.subscriptionList
  const scrollTop = list.scrollTop
  list.replaceChildren()
  if (initialLoading) {
    list.append(createSkeleton(3))
    return
  }
  if (appState === null) {
    list.append(createEmptyState('订阅信息暂不可用', '请检查应用状态后重试。', { compact: true, icon: 'i-alert' }))
    return
  }
  if (appState.subscriptions.length === 0) {
    list.append(createEmptyState('还没有订阅', '添加订阅后即可获取并管理节点。', {
      compact: true,
      action: 'add',
      actionLabel: '添加第一个订阅',
      icon: 'i-link',
    }))
    return
  }

  const fragment = document.createDocumentFragment()
  for (const subscription of appState.subscriptions) {
    const selected = subscription.id === appState.current_subscription
    const item = document.createElement('div')
    item.className = `subscription-item${selected ? ' is-selected' : ''}`
    item.setAttribute('role', 'listitem')

    const select = document.createElement('button')
    select.type = 'button'
    select.className = 'subscription-select'
    select.dataset.action = 'select-subscription'
    select.dataset.id = subscription.id
    select.disabled = !canInteract() || selected
    select.setAttribute('aria-pressed', String(selected))
    select.title = selected ? `当前订阅：${subscription.name}` : `选择订阅：${subscription.name}`
    const radio = document.createElement('span')
    radio.className = 'subscription-radio'
    const copy = document.createElement('span')
    copy.className = 'subscription-copy'
    const name = document.createElement('span')
    name.className = 'subscription-name'
    name.textContent = subscription.name
    name.title = subscription.name
    const meta = document.createElement('span')
    meta.className = 'subscription-meta'
    meta.textContent = `${subscription.nodes.length} 个节点`
    copy.append(name, meta)
    select.append(radio, copy)

    const actions = document.createElement('div')
    actions.className = 'subscription-actions'
    const edit = createButton('', 'edit-subscription')
    edit.dataset.id = subscription.id
    edit.disabled = !canInteract()
    edit.setAttribute('aria-label', `编辑订阅 ${subscription.name}`)
    edit.title = '编辑订阅'
    edit.append(createIcon('i-edit'))
    const update = createButton('', 'update-subscription')
    update.dataset.id = subscription.id
    update.disabled = !canInteract()
    update.classList.toggle('is-spinning', busy === `update:${subscription.id}`)
    update.setAttribute('aria-label', `更新订阅 ${subscription.name}`)
    update.title = '更新此订阅'
    update.append(createIcon('i-refresh'))
    const remove = createButton('', 'delete-subscription')
    remove.dataset.id = subscription.id
    remove.disabled = !canInteract()
    remove.setAttribute('aria-label', `删除订阅 ${subscription.name}`)
    remove.title = '删除订阅'
    remove.append(createIcon('i-trash'))
    actions.append(edit, update, remove)
    item.append(select, actions)
    fragment.append(item)
  }
  list.append(fragment)
  list.scrollTop = scrollTop
}

function formatDelay(delay: number | null): { text: string; className: string } {
  if (delay === null || !Number.isFinite(delay)) return { text: '未测速', className: 'is-unknown' }
  if (delay <= 0) return { text: '超时', className: 'is-bad' }
  if (delay <= 180) return { text: `${Math.round(delay)} ms`, className: 'is-good' }
  if (delay <= 400) return { text: `${Math.round(delay)} ms`, className: 'is-medium' }
  return { text: `${Math.round(delay)} ms`, className: 'is-bad' }
}

function renderNodes(): void {
  const list = elements.nodeList
  const scrollTop = list.scrollTop
  const subscription = currentSubscription()
  const nodes = subscription?.nodes ?? []
  const autoSelect = appState?.auto_select ?? false
  elements.nodeCount.textContent = String(nodes.length)
  elements.nodesSubtitle.textContent = subscription
    ? `${subscription.name} · 点击节点即可切换出口`
    : '选择订阅后可查看可用节点'
  elements.nodesSubtitle.title = subscription?.name ?? ''
  elements.autoLockNote.hidden = !autoSelect
  elements.nodeListSummary.textContent = subscription
    ? `${nodes.length} 个节点 · ${autoSelect ? '自动选择已开启' : '点击节点切换出口'}`
    : '等待选择订阅'
  elements.nodeListSummary.title = subscription?.name ?? ''

  list.replaceChildren()
  if (initialLoading) {
    list.append(createSkeleton(7))
    return
  }
  if (appState === null) {
    list.append(createEmptyState('节点信息暂不可用', '无法读取应用状态，请使用上方错误提示中的重试按钮。', { icon: 'i-alert' }))
    return
  }
  if (!subscription) {
    list.append(createEmptyState(
      appState.subscriptions.length === 0 ? '等待添加订阅' : '尚未选择订阅',
      appState.subscriptions.length === 0 ? '先在左侧添加订阅，节点会显示在这里。' : '从左侧订阅列表中选择一个订阅。',
      { icon: 'i-nodes' },
    ))
    return
  }
  if (nodes.length === 0) {
    list.append(createEmptyState('当前订阅没有节点', '更新订阅以获取最新节点，或检查订阅地址是否有效。', {
      action: 'update-current',
      actionLabel: '更新当前订阅',
      icon: 'i-refresh',
    }))
    return
  }

  const fragment = document.createDocumentFragment()
  for (const node of nodes) {
    const selected = node.name === appState.current_node
    const row = document.createElement('button')
    row.type = 'button'
    row.className = `node-row${selected ? ' is-selected' : ''}${busy === `node:${node.name}` ? ' is-busy' : ''}`
    row.dataset.action = 'select-node'
    row.dataset.name = node.name
    row.disabled = !canInteract() || autoSelect
    row.setAttribute('role', 'listitem')
    row.setAttribute('aria-pressed', String(selected))
    row.title = autoSelect ? '自动选择开启时无法手动选择节点' : `使用节点：${node.name}`

    const main = document.createElement('span')
    main.className = 'node-main'
    const dot = document.createElement('span')
    dot.className = 'node-state-dot'
    const name = document.createElement('span')
    name.className = 'node-name'
    name.textContent = node.name
    name.title = `${node.name} · ${node.server}:${node.port}`
    main.append(dot, name)

    const protocol = document.createElement('span')
    protocol.className = 'protocol-badge'
    protocol.textContent = node.protocol || '未知'
    protocol.title = node.protocol || '未知协议'

    const delay = formatDelay(node.delay)
    const delayElement = document.createElement('span')
    delayElement.className = `delay-value ${delay.className}`
    delayElement.textContent = delay.text

    const check = document.createElement('span')
    check.className = 'node-check'
    check.append(createIcon('i-check'))
    row.append(main, protocol, delayElement, check)
    fragment.append(row)
  }
  list.append(fragment)
  list.scrollTop = scrollTop
}

function renderActions(): void {
  const state = appState
  const subscription = currentSubscription()
  elements.addSubscription.disabled = !canInteract()
  elements.updateAll.disabled = !canInteract() || (state?.subscriptions.length ?? 0) === 0
  elements.updateAll.classList.toggle('is-loading', busy === 'update-all')
  elements.updateAllLabel.textContent = busy === 'update-all' ? '正在更新全部…' : '更新全部订阅'
  const refreshing = state?.refreshing === true
  elements.refreshBest.disabled = !canInteract() || busy === 'auto-select' || currentNodes().length === 0
  elements.refreshBest.classList.toggle('is-loading', refreshing)
  const progress = state?.refresh_progress ?? null
  elements.refreshBestLabel.textContent = refreshing
    ? progress && progress.total > 0
      ? `取消测速 ${progress.completed}/${progress.total}`
      : '取消测速'
    : '立即选优'
  elements.refreshBest.title = !subscription
    ? '请先选择订阅'
    : refreshing
      ? '点击取消本轮节点选优'
      : '测速并按当前选优策略切换节点'
}

function strategyLabel(strategy: SelectionStrategy | undefined): string {
  if (strategy === 'stable') return '稳定优先'
  if (strategy === 'quality') return '综合质量'
  if (strategy === 'adaptive') return '自适应'
  return '最低延迟'
}

function formatDuration(since: number | null | undefined): string {
  if (since === null || since === undefined) return '未知'
  const seconds = Math.max(0, Math.floor((Date.now() - since) / 1000))
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor((seconds % 3600) / 60)
  const rest = seconds % 60
  if (hours > 0) return `${hours} 小时 ${minutes} 分`
  if (minutes > 0) return `${minutes} 分 ${rest} 秒`
  return `${rest} 秒`
}

function connectionStateLabel(value: string | undefined): string {
  switch (value) {
    case 'connected': return '已连接'
    case 'degraded': return '连接降级'
    case 'recovering': return '正在自愈'
    case 'connecting': return '正在连接'
    case 'stopping': return '正在停止'
    case 'error':
    case 'failed': return '连接失败'
    case 'disconnected':
    case 'stopped': return '未连接'
    default: return value || '未知'
  }
}

function formatTimestamp(value: number | null | undefined): string {
  if (value === null || value === undefined) return '未知'
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? '未知' : date.toLocaleString()
}

function formatMetric(value: number | null | undefined, digits: number, unit: string): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return '未知'
  return `${value.toFixed(digits)}${unit}`
}

function renderDiagnostics(): void {
  const diagnostics = appState?.diagnostics ?? null
  const quality = diagnostics?.quality ?? null
  elements.diagnosticsSummary.textContent = diagnostics
    ? `${connectionStateLabel(diagnostics.connection_state)} · 策略：${strategyLabel(diagnostics.strategy)}`
    : '—'
  elements.diagState.textContent = connectionStateLabel(diagnostics?.connection_state)
  elements.diagReason.textContent = diagnostics?.reason || '无'
  elements.diagSwitch.textContent = diagnostics?.last_switch_reason || '尚无切换记录'
  elements.diagNodeId.textContent = diagnostics?.current_node_id || '未知'
  elements.diagScore.textContent = quality?.total === null || quality?.total === undefined
    ? '未知'
    : `${quality.total.toFixed(1)} 分`
  elements.diagConfidence.textContent = quality
    ? `${Math.round(quality.confidence * 100)}% / ${quality.samples} 次`
    : '未知'
  elements.diagSuccess.textContent = quality?.success_rate === null || quality?.success_rate === undefined
    ? '未知'
    : `${(quality.success_rate * 100).toFixed(1)}%`
  elements.diagLatency.textContent = quality
    ? `${formatMetric(quality.latency_p50_ms, 0, ' ms')} / ${formatMetric(quality.latency_p95_ms, 0, ' ms')}`
    : '未知'
  elements.diagJitter.textContent = quality
    ? `${formatMetric(quality.jitter_ms, 0, ' ms')} / ${formatMetric(quality.throughput_mbps, 1, ' Mbps')}`
    : '未知'
  elements.diagFailures.textContent = diagnostics
    ? `${diagnostics.consecutive_failures} 次 / ${diagnostics.recovery_attempts} 次`
    : '—'
  elements.diagChecked.textContent = formatTimestamp(diagnostics?.last_check_at)
  const trend = diagnostics?.latency_trend ?? []
  elements.diagTrend.textContent = trend.length > 0
    ? trend.map((value) => `${value}ms`).join(' → ')
    : '未知'
  elements.diagDuration.textContent = formatDuration(diagnostics?.connection_since ?? null)
  const cpu = diagnostics?.core_cpu_seconds
  const rss = diagnostics?.core_rss_bytes
  elements.diagResource.textContent = cpu === null || cpu === undefined
    && (rss === null || rss === undefined)
    ? '未知'
    : `${cpu === null || cpu === undefined ? '未知' : `${cpu.toFixed(1)} 秒`} / ${rss === null || rss === undefined ? '未知' : `${(rss / 1024 / 1024).toFixed(1)} MB`}`
  elements.diagThroughput.textContent = diagnostics?.core_throughput_mbps === null || diagnostics?.core_throughput_mbps === undefined
    ? `未知${diagnostics?.active_transfer ? ' · 传输活跃' : ''}`
    : `${diagnostics.core_throughput_mbps.toFixed(2)} Mbps${diagnostics.active_transfer ? ' · 传输活跃' : ''}`
  elements.diagRevision.textContent = diagnostics
    ? `#${diagnostics.subscription_revision}`
    : '—'
  elements.diagExport.disabled = !canInteract()
}

function renderDialogState(): void {
  const addBusy = busy === 'add'
  elements.addName.disabled = busy !== null
  elements.addUrl.disabled = busy !== null
  elements.confirmAdd.disabled = busy !== null
  elements.confirmAdd.classList.toggle('is-loading', addBusy)
  elements.confirmAddLabel.textContent = addBusy ? '正在添加…' : '添加订阅'
  const editBusy = busy === 'edit'
  elements.editName.disabled = busy !== null
  elements.editUrl.disabled = busy !== null
  elements.confirmEdit.disabled = busy !== null
  elements.confirmEdit.classList.toggle('is-loading', editBusy)
  elements.confirmEditLabel.textContent = editBusy ? '正在保存…' : '保存修改'
  elements.confirmDelete.disabled = busy !== null
  elements.confirmDelete.classList.toggle('is-loading', busy === 'delete')
  elements.confirmDeleteLabel.textContent = busy === 'delete' ? '正在删除…' : '删除订阅'
  document.querySelectorAll<HTMLButtonElement>('[data-close-dialog]').forEach((button) => {
    button.disabled = busy !== null
  })
}

let hiddenRenderPending = false

function render(): void {
  if (document.visibilityState === 'hidden') {
    hiddenRenderPending = true
    return
  }
  hiddenRenderPending = false
  renderStatus()
  renderError()
  renderConnection()
  renderSubscriptions()
  renderNodes()
  renderActions()
  renderDiagnostics()
  renderDialogState()
}

function setAddFormError(message: string | null): void {
  elements.addFormError.hidden = message === null
  elements.addFormError.textContent = message ?? ''
}

function setEditFormError(message: string | null): void {
  elements.editFormError.hidden = message === null
  elements.editFormError.textContent = message ?? ''
}

function openAddDialog(): void {
  if (!canInteract()) return
  elements.addForm.reset()
  setAddFormError(null)
  elements.addDialog.showModal()
  window.setTimeout(() => elements.addName.focus(), 0)
}

function openEditDialog(id: string): void {
  if (!canInteract() || !appState) return
  const subscription = appState.subscriptions.find((item) => item.id === id)
  if (!subscription) return
  pendingEditId = id
  elements.editName.value = subscription.name
  elements.editUrl.value = subscription.url
  setEditFormError(null)
  elements.editDialog.showModal()
  window.setTimeout(() => elements.editName.focus(), 0)
}

function openDeleteDialog(id: string): void {
  if (!canInteract() || !appState) return
  const subscription = appState.subscriptions.find((item) => item.id === id)
  if (!subscription) return
  pendingDeleteId = id
  elements.deleteSubscriptionName.textContent = subscription.name
  elements.deleteDialog.showModal()
}

function closeDialog(id: string): void {
  if (busy !== null) return
  const dialog = document.getElementById(id)
  if (dialog instanceof HTMLDialogElement) dialog.close()
}

elements.addSubscription.addEventListener('click', openAddDialog)

elements.updateAll.addEventListener('click', () => {
  void runCommand('update-all', 'update_all_subscriptions', undefined, '全部订阅已更新')
})

elements.refreshBest.addEventListener('click', () => {
  if (appState?.refreshing) {
    void runCommand('refresh-cancel', 'cancel_refresh', undefined, '已取消本轮选优')
    return
  }
  void runCommand('refresh-best', 'start_refresh_best_node', undefined, '已开始测速选优')
})

elements.diagExport.addEventListener('click', async () => {
  if (!canInteract()) return
  try {
    const result = await invoke<{ path: string }>('export_diagnostics')
    showToast(`诊断已导出：${result.path}`)
  } catch (error) {
    showError(`导出诊断失败：${formatError(error)}`)
  }
})

elements.proxyToggle.addEventListener('click', () => {
  if (!appState) return
  const enabled = !appState.system_proxy_enabled
  void runCommand('proxy', 'set_proxy_enabled', { enabled }, enabled ? '系统代理已开启' : '系统代理已关闭')
})

elements.autoSelectToggle.addEventListener('change', () => {
  const enabled = elements.autoSelectToggle.checked
  pendingAutoSelect = enabled
  render()
  void runCommand('auto-select', 'set_auto_select', { enabled }, enabled ? '自动选择已开启' : '自动选择已关闭，可手动选择节点')
    .finally(() => {
      pendingAutoSelect = null
      render()
    })
})

elements.autoStartToggle.addEventListener('change', () => {
  const enabled = elements.autoStartToggle.checked
  void runCommand('auto-start', 'set_auto_start', { enabled }, enabled ? '已开启隐藏开机自启动' : '已关闭开机自启动')
})

elements.silentStartToggle.addEventListener('change', () => {
  const enabled = elements.silentStartToggle.checked
  void runCommand('silent-start', 'set_silent_start', { enabled }, enabled ? '登录后将静默启动代理，不显示主窗口' : '已关闭静默启动')
})

elements.tunToggle.addEventListener('change', () => {
  const enabled = elements.tunToggle.checked
  void runCommand('tun', 'set_tun_enabled', { enabled }, enabled ? 'TUN 全局模式已开启' : 'TUN 全局模式已关闭，已恢复原代理')
})

elements.coreSelect.addEventListener('change', () => {
  const preference = elements.coreSelect.value as CorePreference
  const label = preference === 'auto' ? '自动（按节点协议）' : preference === 'xray' ? 'Xray' : 'Mihomo'
  void runCommand('core', 'set_core_preference', { preference }, `代理核心已切换为 ${label}`)
})

elements.strategySelect.addEventListener('change', () => {
  const strategy = elements.strategySelect.value as SelectionStrategy
  void runCommand('strategy', 'set_selection_strategy', { strategy }, `选优策略已切换为 ${strategyLabel(strategy)}`)
})

elements.activationPolicySelect.addEventListener('change', () => {
  const policy = elements.activationPolicySelect.value as CoreActivationPolicy
  const label = policy === 'idle' ? '空闲' : policy === 'manual' ? '手动' : '立即'
  void runCommand('activation-policy', 'set_core_activation_policy', { policy }, `核心更新激活策略已设为${label}`)
})

elements.proxyPort.addEventListener('change', () => {
  const port = Number(elements.proxyPort.value)
  if (!Number.isInteger(port) || port < 1024 || port > 65535) {
    showError('端口需要在 1024-65535 之间')
    render()
    return
  }
  void runCommand('proxy-port', 'set_proxy_port', { port }, `代理端口已切换为 ${port}`)
})

elements.updateInterval.addEventListener('change', () => {
  const minutes = Number(elements.updateInterval.value)
  void runCommand('update-interval', 'set_update_interval', { minutes }, `订阅将每 ${minutes} 分钟自动更新`)
})

elements.autoUpdateToggle.addEventListener('change', () => {
  const enabled = elements.autoUpdateToggle.checked
  void runCommand('auto-update', 'set_auto_update', { enabled }, enabled ? '自动更新已开启' : '自动更新已关闭')
})

elements.checkCoreUpdate.addEventListener('click', async () => {
  if (busy === 'core-update') {
    try {
      await invoke('cancel_core_update')
      showToast('已请求取消核心更新')
    } catch (error) {
      showError(`取消失败：${formatError(error)}`)
    }
    return
  }
  if (!canInteract()) return
  busy = 'core-update'
  localError = null
  stateRequestId += 1
  stateLoading = false
  render()
  try {
    const result = await invoke<CoreUpdateResult>('check_core_update')
    if (result.errors?.length) {
      if (result.updated?.length) {
        showToast(`部分核心已更新：${result.updated.join('、')}`)
      }
      showError(`核心更新未完全成功：${result.errors.join('；')}`, '核心更新失败')
    } else if (result.updated?.length) {
      showToast(`核心已更新并重载：${result.updated.join('、')}`)
    } else {
      showToast(`核心已是最新：${result.xray} / ${result.mihomo}`)
    }
  } catch (error) {
    showError(`核心更新失败：${formatError(error)}`)
  } finally {
    busy = null
    render()
    void loadState(true)
  }
})

elements.checkUpdate.addEventListener('click', () => {
  if (busy !== null) return
  if (appState?.update?.available) {
    void runCommand('update-install', 'install_update', undefined, '正在下载并安装新版本…')
    return
  }
  void runCommand('update-check', 'check_update', undefined, '已获取最新版本信息')
})

elements.subscriptionList.addEventListener('click', (event) => {
  const target = event.target
  if (!(target instanceof Element)) return
  const button = target.closest<HTMLButtonElement>('button[data-action]')
  if (!button || button.disabled || busy !== null) return
  const action = button.dataset.action
  const id = button.dataset.id
  if (action === 'add') {
    openAddDialog()
    return
  }
  if (!id || !appState) return
  const subscription = appState.subscriptions.find((item) => item.id === id)
  if (!subscription) return
  if (action === 'select-subscription') {
    void runCommand(`subscription:${id}`, 'select_subscription', { id }, `已选择订阅「${subscription.name}」`)
  } else if (action === 'edit-subscription') {
    openEditDialog(id)
  } else if (action === 'update-subscription') {
    void runCommand(`update:${id}`, 'update_subscription', { id }, `订阅「${subscription.name}」已更新`)
  } else if (action === 'delete-subscription') {
    openDeleteDialog(id)
  }
})

elements.nodeList.addEventListener('click', (event) => {
  const target = event.target
  if (!(target instanceof Element)) return
  const button = target.closest<HTMLButtonElement>('button[data-action]')
  if (!button || button.disabled || busy !== null || !appState) return
  if (button.dataset.action === 'update-current') {
    const subscription = currentSubscription()
    if (subscription) {
      void runCommand(`update:${subscription.id}`, 'update_subscription', { id: subscription.id }, `订阅「${subscription.name}」已更新`)
    }
    return
  }
  if (button.dataset.action !== 'select-node' || appState.auto_select) return
  const name = button.dataset.name
  if (!name || name === appState.current_node) return
  void runCommand(`node:${name}`, 'select_node', { name }, `已切换到节点「${name}」`)
})

elements.addForm.addEventListener('submit', (event) => {
  event.preventDefault()
  if (busy !== null) return
  const name = elements.addName.value.trim()
  const url = elements.addUrl.value.trim()
  if (!name) {
    setAddFormError('请输入订阅名称。')
    elements.addName.focus()
    return
  }
  if (!url) {
    setAddFormError('请输入订阅地址。')
    elements.addUrl.focus()
    return
  }
  try {
    const parsedUrl = new URL(url)
    if (parsedUrl.protocol !== 'http:' && parsedUrl.protocol !== 'https:') throw new Error('protocol')
  } catch {
    setAddFormError('订阅地址无效，请输入完整的 http:// 或 https:// 地址。')
    elements.addUrl.focus()
    return
  }
  void runCommand('add', 'add_subscription', { name, url }, `订阅「${name}」已添加`).then((result) => {
    if (result) elements.addDialog.close()
  })
})

elements.editForm.addEventListener('submit', (event) => {
  event.preventDefault()
  if (busy !== null || !pendingEditId) return
  const id = pendingEditId
  const name = elements.editName.value.trim()
  const url = elements.editUrl.value.trim()
  if (!name) {
    setEditFormError('请输入订阅名称。')
    elements.editName.focus()
    return
  }
  if (!url) {
    setEditFormError('请输入订阅地址。')
    elements.editUrl.focus()
    return
  }
  try {
    const parsedUrl = new URL(url)
    if (parsedUrl.protocol !== 'http:' && parsedUrl.protocol !== 'https:') throw new Error('protocol')
  } catch {
    setEditFormError('订阅地址无效，请输入完整的 http:// 或 https:// 地址。')
    elements.editUrl.focus()
    return
  }
  void runCommand('edit', 'edit_subscription', { id, name, url }, `订阅「${name}」已更新`).then((result) => {
    if (!result) return
    if (result.last_error) {
      setEditFormError(result.last_error)
      return
    }
    pendingEditId = null
    elements.editDialog.close()
  })
})

elements.confirmDelete.addEventListener('click', () => {
  if (!pendingDeleteId || busy !== null || !appState) return
  const id = pendingDeleteId
  const subscription = appState.subscriptions.find((item) => item.id === id)
  if (!subscription) return
  void runCommand('delete', 'delete_subscription', { id }, `订阅「${subscription.name}」已删除`).then((result) => {
    if (result) {
      pendingDeleteId = null
      elements.deleteDialog.close()
    }
  })
})

elements.errorRetry.addEventListener('click', () => {
  void loadState()
})

elements.errorClose.addEventListener('click', () => {
  if (localError) {
    localError = null
  } else if (appState?.last_error) {
    dismissedBackendError = appState.last_error
  }
  renderError()
})

document.querySelectorAll<HTMLButtonElement>('[data-close-dialog]').forEach((button) => {
  button.addEventListener('click', () => closeDialog(button.dataset.closeDialog ?? ''))
})

for (const dialog of [elements.addDialog, elements.editDialog, elements.deleteDialog]) {
  dialog.addEventListener('cancel', (event) => {
    if (busy !== null) event.preventDefault()
  })
}

for (const input of [elements.addName, elements.addUrl]) {
  input.addEventListener('input', () => setAddFormError(null))
}

for (const input of [elements.editName, elements.editUrl]) {
  input.addEventListener('input', () => setEditFormError(null))
}

window.addEventListener('focus', () => {
  if (appState !== null) void loadState(true)
})

document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible') {
    if (hiddenRenderPending) render()
    if (appState !== null) void loadState(true)
  }
})

window.setInterval(() => {
  if (document.visibilityState === 'visible' && appState !== null) void loadState(true)
}, 2000)

async function startApp(): Promise<void> {
  try {
    await listen<AppState>('ex1-state', (event) => {
      if (busy === null) applyState(event.payload)
    })
  } catch (error) {
    showError(formatError(error), '无法订阅后台状态')
  }
  render()
  await loadState()
}

void startApp()

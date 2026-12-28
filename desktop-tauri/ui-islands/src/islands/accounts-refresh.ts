import { t } from '../i18n'
import { errorMessage, shared, toast } from './accounts-shared'
import { getStore, patch, requestDetailRecovery } from './accounts-store'
import { invalidateAccountDetails } from './accounts-list-api'
import { refreshProxyPool } from './proxy-pool-cache'
import { syncBalancesSnapshot } from './accounts-usage'

let refreshSubscribed = false

export function installListRefresh(): void {
  if (refreshSubscribed) return
  const app = shared().wbApp
  if (!app?.getRefreshStatus || !app.subscribeRefresh) return
  refreshSubscribed = true
  const getStatus = app.getRefreshStatus
  const sync = () => {
    const status = getStatus()
    const store = getStore()
    if (store.listError === status.error) return
    patch({ listError: status.error })
  }
  app.subscribeRefresh(sync)
  sync()
}

export async function refreshList(options: { feedback?: boolean } = {}): Promise<boolean> {
  installListRefresh()
  if (options.feedback) patch({ listBusy: true })
  try {
    const refresh = shared().wbApp?.refresh
    if (!refresh) throw new Error(t('Account refresh is unavailable. Reopen the page'))
    const applied = await refresh()
    if (options.feedback) await Promise.allSettled([refreshProxyPool(), syncBalancesSnapshot()])
    if (applied) {
      if (getStore().listError) patch({ listError: '' })
      void shared().wbProviders?.refreshCustom?.()
      if (options.feedback) invalidateAccountDetails(getStore().visibleUsageIds)
      requestDetailRecovery()
    }
    if (options.feedback) {
      if (applied) toast(t('Account list refreshed'))
      else toast(t('Failed to refresh accounts: {message}', { message: getStore().listError || t('Request failed') }), 'err')
    }
    return applied
  } catch (error) {
    const message = errorMessage(error)
    patch({ listBusy: false, listError: message })
    if (options.feedback) toast(t('Failed to refresh accounts: {message}', { message }), 'err')
    return false
  } finally {
    if (options.feedback) patch({ listBusy: false })
  }
}

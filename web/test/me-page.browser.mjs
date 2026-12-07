import assert from 'node:assert/strict'
import { mkdir } from 'node:fs/promises'
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright')
const browser = await chromium.launch({ headless: true, executablePath: process.env.PLAYWRIGHT_EXECUTABLE })
const base = process.env.STEVE_TEST_WEB || 'http://127.0.0.1:5195'
const ME_CLOCK_START_MS = Date.UTC(2030, 0, 1, 12, 0, 0)
// Exceeds useHubQuery's 150ms default debounce so unintended refetches would fire within this tick.
const HUB_EVENT_DEBOUNCE_FLUSH_MS = 250
const INITIAL_SETTLE_MS = 50
const errors = []
const puts = []
let png
const attr = (id, key, value, source = 'me', status = 'confirmed') => ({id, key, label:key, value, source, source_label: source === 'me' ? '你确认' : 'Hub 用户资料', status, level:'public'})
let contact = {id:'me1', name:'Morgan', is_me:true, kind:'real', aliases:[], rels:['me'], tags:[], org:{id:'org_1',name:'Acme',title:null,dept:null}, avatar:null, note:'Long original note remains verbatim. '.repeat(30), status:'active', visibility:'private', profile:{checked:1,next_check:null,source:null,fields:{}},jobs:[],attrs:[attr('a1','call','Morgan'),attr('a2','call_external','Morgan Smith'),attr('a3','email','morgan@example.test','profile'),attr('a4','role','Engineer','agent','candidate'),attr('a5','project','Portable tools','agent','candidate')],teams:[],merges:[],reports_to:[]}
const installMeRoute = async (targetPage, { failContact = () => false } = {}) => {
 const counts = { personasGets: 0, spacesGets: 0, holdingsGets: 0, contactGets: 0, accountsGets: 0, itemsGets: 0, timelineGets: 0, memoriesGets: 0, orgGets: 0 }
 const resetAllCounts = () => { for (const k of Object.keys(counts)) counts[k] = 0 }
 targetPage.on('pageerror', e => errors.push(e.message))
 await targetPage.route('**/api/**', async route => {
  const u = new URL(route.request().url()), method = route.request().method()
  if (!u.pathname.startsWith('/api/')) return route.continue()
  let data = []
  if (u.pathname === '/api/me/contact' || u.pathname === '/api/contacts/me') {
   if (method === 'GET') counts.contactGets++
   if (failContact()) return route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'temporary outage' }) })
   data = contact
  }
  else if (u.pathname === '/api/contacts/me1/avatar' && method === 'PUT') {
   puts.push(route.request().postDataBuffer());contact={...contact,avatar:{file:'avatar1'}};data=contact
  } else if (u.pathname === '/api/contacts/me1/avatar' && method === 'DELETE') {
   contact={...contact,avatar:null};data=contact
  } else if (u.pathname === '/api/files/avatar1') return route.fulfill({contentType:'image/png',body:png})
  else if (u.pathname.startsWith('/api/attrs/') && method === 'PATCH') {
   const id=u.pathname.split('/').at(-1), body=route.request().postDataJSON()
   contact={...contact, attrs:contact.attrs.map(a=>a.id===id?{...a,...body,source:body.status==='confirmed'?'me':a.source,source_label:body.status==='confirmed'?'你确认':a.source_label}:a)};data={ok:true}
  } else if (u.pathname === '/api/parties/me1/attrs' && method === 'POST') {
   const body=route.request().postDataJSON();contact={...contact,attrs:[...contact.attrs,attr('scope1',body.key,body.value)]};data={ok:true}
  } else if(u.pathname==='/api/personas') { counts.personasGets++; data=[{id:'persona1',name:'Project helper'}] }
  else if(u.pathname==='/api/spaces') { counts.spacesGets++; data=[{id:'space1',name:'Project room',status:'active'}] }
  else if(u.pathname==='/api/people/me1/holdings') { counts.holdingsGets++; data={accounts:[],responsible:[{role:'owner',role_label:'负责人',source:'manual',status:'confirmed',decision_id:null,others:[],object:{object_type:'connection',object_id:'con_1',type_label:'Connection',name:'飞书 Bot',kind:null,detail:'',party_id:null}}]} }
  else if(u.pathname==='/api/parties/me1/items') { counts.itemsGets++; data=[] }
  else if(u.pathname==='/api/parties/me1/timeline') { counts.timelineGets++; data=[] }
  else if(u.pathname==='/api/parties/me1/memories') { counts.memoriesGets++; data=[] }
  else if(u.pathname==='/api/orgs/org_1') { counts.orgGets++; data={id:'org_1',name:'Acme',aliases:[],kind:null,domains:[],note:'',tags:[],attrs:[],people:[],revision:1} }
  else if(u.pathname==='/api/accounts') { counts.accountsGets++; data=[
   {id:'mail1', system:{id:'mail',name:'Email'},handle:'morgan@example.test',handle_opaque:false,source_label:'Connected',source:'manual'},
   {id:'mail2',system:{id:'mail',name:'Email'},handle:'work@example.test',handle_opaque:false,source_label:'Connected',source:'manual'},
   {id:'fs_native',system:{id:'feishu',name:'飞书',kind:'comm'},kind:'personal',handle:'on_57d81faa093cd4bd01372f0f4cb0c665',handle_opaque:true,handles:[{handle:'on_57d81faa093cd4bd01372f0f4cb0c665',opaque:true,connection_id:null},{handle:'ou_082e2586aa11',opaque:true,connection_id:'con_bot'}],display_name:'',label:'Morgan',verified:true,source:'sync',source_label:'飞书通讯录',connection:null},
   {id:'fs_openlark',system:{id:'feishu',name:'飞书',kind:'comm'},kind:'personal',handle:'lark-1:id:7308551234',handle_opaque:true,handles:[{handle:'lark-1:id:7308551234',opaque:true,connection_id:null}],display_name:'Morgan',label:'Morgan',verified:true,source:'connect',source_label:'你接入',connection:{id:'con_1',status:'ok',caps:['msg.receive','msg.send_as_user'],last_sync:100,adapter:'ext_ws',identity:'self',plugin_id:'openlark',tenant_name:'Acme'}},
   {id:'fs_conn',system:{id:'feishu',name:'飞书',kind:'comm'},kind:'personal',handle:'lark-conn-1:id:7308551234',handle_opaque:true,handles:[{handle:'lark-conn-1:id:7308551234',opaque:true,connection_id:null}],display_name:'Morgan',label:'Morgan',verified:true,source:'connect',source_label:'你接入',connection:{id:'con_2',status:'ok',caps:['cal.read'],last_sync:100,adapter:'ext_ws',identity:'self',plugin_id:'openlark-connector',tenant_name:null}},
  ] }
  else if(u.pathname.includes('/holdings')) data={accounts:[],responsible:[]}
  return route.fulfill({contentType:'application/json',body:JSON.stringify(data)})
 })
 return { counts, resetAllCounts }
}
const page = await browser.newPage({ locale: 'zh-CN' })
await installMeRoute(page)
const fits = async () => assert.equal(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth),true,'no horizontal overflow')
try {
 // 1) Deterministic SSE scoping & error-state filtering on dedicated clock-controlled pages (no wall-clock sleeps)
 {
  const ssePage = await browser.newPage({ locale: 'zh-CN' })
  await ssePage.clock.install({ time: ME_CLOCK_START_MS })
  const { counts, resetAllCounts } = await installMeRoute(ssePage)
  const dispatch = async (ev, waitMs = HUB_EVENT_DEBOUNCE_FLUSH_MS) => {
   await ssePage.evaluate((detail) => {
    window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail }))
   }, ev)
   await ssePage.clock.runFor(waitMs)
  }
  await ssePage.goto(base + '/test/fixtures/people-management.html?me')
  await ssePage.locator('[data-me-facts]').waitFor()
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.itemsGets, 0, 'items must not load while profile tab is active')
  assert.equal(counts.timelineGets, 0, 'timeline must not load while profile tab is active')
  assert.equal(counts.memoriesGets, 0, 'memories must not load while profile tab is active')

  resetAllCounts()
  await ssePage.evaluate(() => {
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'patch', ops: [] } }))
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'pty_other' } }))
  })
  await ssePage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
  assert.equal(counts.personasGets, 0, 'MeFacts targets must not refetch /personas on patch events')
  assert.equal(counts.spacesGets, 0, 'MeFacts targets must not refetch /spaces on patch events')
  assert.equal(counts.holdingsGets, 0, 'ResponsibleSection must ignore patch and unrelated party events')
  assert.equal(counts.contactGets, 0, 'ContactView must ignore patch and unrelated party events')
  assert.equal(counts.accountsGets, 0, 'ContactBody accounts must ignore patch and unrelated party events')
  assert.equal(counts.itemsGets, 0, 'ContactBody items must ignore patch and unrelated party events')
  assert.equal(counts.timelineGets, 0, 'ContactBody timeline must ignore patch and unrelated party events')
  assert.equal(counts.memoriesGets, 0, 'ContactBody memories must ignore patch and unrelated party events')
  assert.equal(counts.orgGets, 0, 'ContactBody org must ignore patch and unrelated party events')

  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/contacts/me'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/accounts'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/orgs/org_1'),
   dispatch({ type: 'party', id: 'me1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.contactGets, 1, 'ContactView must refresh once on own party event')
  assert.equal(counts.accountsGets, 1, 'ContactBody accounts must refresh once on own party event')
  assert.equal(counts.orgGets, 1, 'ContactBody org must refresh once on own party event')
  assert.equal(counts.itemsGets, 0, 'inactive activity items must stay disabled on own party event')
  assert.equal(counts.timelineGets, 0, 'inactive activity timeline must stay disabled on own party event')
  assert.equal(counts.memoriesGets, 0, 'inactive activity memories must stay disabled on own party event')

  resetAllCounts()
  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/accounts'),
   dispatch({ type: 'account_config', id: 'acc_1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.accountsGets, 1, 'ContactBody accounts must refresh once on account_config event')
  assert.equal(counts.contactGets, 0, 'ContactView must ignore account_config events')

  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/items'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/timeline'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/memories'),
   ssePage.locator('[data-contact-tabs]').getByText('互动记录与待办').click(),
  ])
  await ssePage.locator('[data-contact-tab="activity"]').waitFor()
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  resetAllCounts()
  await ssePage.evaluate(() => {
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'patch', ops: [] } }))
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'pty_other' } }))
  })
  await ssePage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
  assert.equal(counts.contactGets, 0, 'activity tab: ContactView ignores patch and foreign party')
  assert.equal(counts.accountsGets, 0, 'activity tab: accounts ignores patch and foreign party')
  assert.equal(counts.itemsGets, 0, 'activity tab: items ignores patch and foreign party')
  assert.equal(counts.timelineGets, 0, 'activity tab: timeline ignores patch and foreign party')
  assert.equal(counts.memoriesGets, 0, 'activity tab: memories ignores patch and foreign party')
  assert.equal(counts.orgGets, 0, 'activity tab: org ignores patch and foreign party')

  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/contacts/me'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/accounts'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/items'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/timeline'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/parties/me1/memories'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/orgs/org_1'),
   dispatch({ type: 'party', id: 'me1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.contactGets, 1)
  assert.equal(counts.accountsGets, 1)
  assert.equal(counts.itemsGets, 1)
  assert.equal(counts.timelineGets, 1)
  assert.equal(counts.memoriesGets, 1)
  assert.equal(counts.orgGets, 1)

  await ssePage.locator('[data-contact-tabs]').getByText('概览与资料').click()
  await ssePage.locator('[data-me-facts]').waitFor()
  resetAllCounts()
  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/personas'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/spaces'),
   dispatch({ type: 'persona', id: 'persona1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.personasGets, 1, 'MeFacts targets must refetch /personas on persona event')
  assert.equal(counts.spacesGets, 1, 'MeFacts targets must refetch /spaces on persona event')

  resetAllCounts()
  await dispatch({ type: 'space', id: 'space1', kind: 'data' })
  assert.equal(counts.personasGets, 0, 'MeFacts targets must ignore data-plane space events')
  assert.equal(counts.spacesGets, 0, 'MeFacts targets must ignore data-plane space events')

  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/personas'),
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/spaces'),
   dispatch({ type: 'space', id: 'space1', kind: 'config' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.personasGets, 1, 'MeFacts targets must refetch /personas on config space event')
  assert.equal(counts.spacesGets, 1, 'MeFacts targets must refetch /spaces on config space event')

  counts.holdingsGets = 0
  await ssePage.locator('[data-contact-tabs]').getByText('关联账号与资产').click()
  await ssePage.locator('[data-contact-tab="assets"]').waitFor()
  await ssePage.locator('[data-holdings]').waitFor()
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  counts.holdingsGets = 0
  await ssePage.evaluate(() => {
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'patch', ops: [] } }))
   window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'pty_other' } }))
  })
  await ssePage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
  assert.equal(counts.holdingsGets, 0, 'ResponsibleSection must ignore patch and unrelated party events on assets tab')
  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/people/me1/holdings'),
   dispatch({ type: 'steward', object_type: 'connection', id: 'con_1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.holdingsGets, 1, 'ResponsibleSection must refresh once on steward event')
  counts.holdingsGets = 0
  await Promise.all([
   ssePage.waitForResponse(r => new URL(r.url()).pathname === '/api/people/me1/holdings'),
   dispatch({ type: 'party', id: 'me1' }),
  ])
  await ssePage.clock.runFor(INITIAL_SETTLE_MS)
  assert.equal(counts.holdingsGets, 1, 'ResponsibleSection must refresh once on own party event')
  await ssePage.close()

  // Error-state tests: when /contacts/me fails, use `st.me.party_id` instead of wildcarding all party events.
  {
   let shouldFail = true
   const errPage = await browser.newPage({ locale: 'zh-CN' })
   await errPage.clock.install({ time: ME_CLOCK_START_MS })
   const { counts: errCounts } = await installMeRoute(errPage, { failContact: () => shouldFail })
   await errPage.goto(base + '/test/fixtures/people-management.html?me&mePartyId=me1')
   await errPage.getByText('联系人载入失败').waitFor()
   await errPage.clock.runFor(INITIAL_SETTLE_MS)
   errCounts.contactGets = 0
   await errPage.evaluate(() => {
    window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'pty_other' } }))
   })
   await errPage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
   assert.equal(errCounts.contactGets, 0, 'ContactView error state must filter via st.me.party_id and ignore foreign party events')

   shouldFail = false
   await Promise.all([
    errPage.waitForResponse(r => new URL(r.url()).pathname === '/api/contacts/me'),
    (async () => {
     await errPage.evaluate(() => {
      window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'me1' } }))
     })
     await errPage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
    })(),
   ])
   await errPage.locator('[data-me-facts]').waitFor()
   assert.equal(errCounts.contactGets, 1, 'ContactView error state must recover once on own st.me.party_id party event')
   await errPage.close()
  }

  // Error-state with no st.me.party_id available must fail closed (no wildcard refetch).
  {
   const anonErrPage = await browser.newPage({ locale: 'zh-CN' })
   await anonErrPage.clock.install({ time: ME_CLOCK_START_MS })
   const { counts: anonCounts } = await installMeRoute(anonErrPage, { failContact: () => true })
   await anonErrPage.goto(base + '/test/fixtures/people-management.html?me')
   await anonErrPage.getByText('联系人载入失败').waitFor()
   await anonErrPage.clock.runFor(INITIAL_SETTLE_MS)
   anonCounts.contactGets = 0
   await anonErrPage.evaluate(() => {
    window.dispatchEvent(new CustomEvent('fixture-hub-event', { detail: { type: 'party', id: 'pty_other' } }))
   })
   await anonErrPage.clock.runFor(HUB_EVENT_DEBOUNCE_FLUSH_MS)
   assert.equal(anonCounts.contactGets, 0, 'ContactView error state without st.me.party_id must not wildcard-subscribe')
   await anonErrPage.close()
  }
 }

 // 2) Standard UI / avatar / edit / responsive layout assertions
 await page.goto(base + '/test/fixtures/people-management.html?me')
 await page.locator('[data-me-facts]').waitFor()
 await page.locator('[data-platform-account="mail1"]').waitFor()
 assert.equal(await page.getByText('morgan@example.test',{exact:true}).count(),1,'matching account and fact share one address row')
 assert.equal(await page.locator('[data-attr="邮箱"] [data-platform-account="mail1"]').getAttribute('href'),'#/settings/connections/accounts/mail1')
 assert.match(await page.locator('[data-platform-account="mail2"]').innerText(),/work@example\.test/,'a different account address remains visible')
 // P0-3: three Feishu accounts merge into one readable identity row without leaking raw IDs or 其他聊天工具
 assert.equal(await page.locator('[data-platform-identity="feishu"]').count(),1,'three Feishu accounts merge into one row')
 const feishuMain = await page.locator('[data-identity-main="feishu"]').innerText()
 assert.match(feishuMain,/Morgan · Acme/)
 assert.match(feishuMain,/以你的身份 · 运行中/)
 assert.ok('Morgan · Acme'.length <= 30)
 const profileBody = await page.locator('[data-me-facts]').innerText()
 for (const forbidden of ['lark-1:id:', 'lark-conn-1:id:', 'on_57d81faa', 'ou_082e2586', '其他聊天工具']) {
  assert.ok(!profileBody.includes(forbidden), `profile must not leak raw identifier ${forbidden}`)
 }
 // Opening the detail drawer reveals all merged raw handles in monospace with one-click copy
 await page.evaluate(() => {
  window.__copied = []
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: async (text) => { window.__copied.push(text) } } })
 })
 await page.locator('[data-identity-main="feishu"]').click()
 await page.locator('[data-identity-sheet="feishu"]').waitFor()
 for (const h of ['lark-1:id:7308551234', 'lark-conn-1:id:7308551234', 'on_57d81faa093cd4bd01372f0f4cb0c665', 'ou_082e2586aa11']) {
  await page.locator(`[data-identity-handle-row="${h}"]`).waitFor()
 }
 await page.locator('[data-copy-handle="lark-1:id:7308551234"]').click()
 await page.waitForFunction(() => window.__copied?.includes('lark-1:id:7308551234'))
 await page.keyboard.press('Escape')
 await page.locator('[data-identity-sheet="feishu"]').waitFor({ state: 'detached' })
 // Assets tab shows "我的账号" with the merged Feishu row and no leaked raw IDs
 await page.locator('[data-contact-tabs]').getByText('关联账号与资产').click()
 await page.locator('[data-contact-tab="assets"] [data-linked-identity="feishu"]').waitFor()
 assert.equal(await page.locator('[data-contact-tab="assets"] [data-linked-identity="feishu"]').count(),1)
 const assetsText = await page.locator('[data-contact-tab="assets"]').innerText()
 for (const forbidden of ['lark-1:id:', 'lark-conn-1:id:', 'on_57d81faa', 'ou_082e2586', '其他聊天工具']) {
  assert.ok(!assetsText.includes(forbidden), `assets tab must not leak ${forbidden}`)
 }
 await page.locator('[data-contact-tabs]').getByText('概览与资料').click()
 await page.locator('[data-me-facts]').waitFor()
 // Keep the original avatar contract covered while the profile layout changes.
 png=Buffer.from((await page.evaluate(()=>{const c=document.createElement('canvas');c.width=c.height=64;return c.toDataURL('image/png')})).split(',')[1],'base64')
 await page.locator('[data-avatar-input]').setInputFiles({name:'wrong.gif',mimeType:'image/gif',buffer:Buffer.from('GIF89a')})
 await page.evaluate(()=>new Promise(resolve=>requestAnimationFrame(resolve)))
 assert.equal(puts.length,0)
 assert.equal(await page.locator('[data-avatar-input]').inputValue(),'')
 await page.locator('[data-avatar-input]').setInputFiles({name:'me.png',mimeType:'image/png',buffer:png})
 await page.locator('[data-avatar-edit] img').waitFor()
 await page.waitForFunction(()=>document.querySelector('[data-avatar-edit] img')?.naturalWidth>0)
 assert.equal(puts.length,1);assert.ok(puts[0].equals(png))
 await page.locator('[data-avatar-edit]').click()
 await page.getByRole('menuitem',{name:'移除头像',exact:true}).click()
 await page.locator('[data-avatar-edit="pick"]').waitFor()
 assert.equal(await page.locator('[data-avatar-edit] img').count(),0)
 assert.equal(await page.locator('[data-fact-group]').count(),4)
 assert.equal(await page.locator('[data-original-note]').getAttribute('open'),null)
 await page.locator('[data-fact-source]').filter({hasText:'账号资料'}).first().waitFor()
 await page.locator('[data-fact-source]').filter({hasText:'推断'}).first().waitFor()
 await page.locator('[data-attr="角色"] [data-fact-confirm]').click()
 await page.locator('[data-attr="角色"] [data-fact-source]').filter({hasText:'你确认'}).waitFor()
 await page.locator('[data-attr="主力项目"] [data-fact-reject]').click()
 await page.locator('[data-attr="主力项目"]').waitFor({state:'detached'})
 await page.getByRole('button',{name:'编辑 Steve 叫你',exact:true}).click()
 await page.getByLabel('修改 Steve 叫你').fill('Mo');await page.keyboard.press('Enter')
 await page.locator('[data-value="Steve 叫你"]').filter({hasText:'Mo'}).waitFor()
 await page.locator('[data-address-overrides] summary').click()
 await page.getByLabel('选择身份或会话',{exact:true}).click()
 await page.getByRole('option',{name:'Project helper',exact:true}).click()
 await page.getByLabel('在这里介绍你的称呼',{exact:true}).fill('Morgan from Project')
 await page.locator('[data-address-overrides]').getByRole('button',{name:'保存',exact:true}).click()
 await page.locator('[data-value]').filter({hasText:'Morgan from Project'}).waitFor()
 assert.deepEqual(JSON.parse(contact.attrs.find(a=>a.key==='call_ext_scope').value),{kind:'persona',id:'persona1',name:'Morgan from Project'})
 await page.locator('[data-address-overrides]').evaluate(el => { el.open = false })
 await page.emulateMedia({ reducedMotion: 'reduce' })
 if(process.env.STEVE_TEST_SCREENSHOTS) await mkdir(process.env.STEVE_TEST_SCREENSHOTS,{recursive:true})
 for(const theme of ['light','dark']) for(const width of [1440,1066,390]) {
  await page.setViewportSize({width,height:1000})
  await page.evaluate(async theme => {
   document.documentElement.classList.toggle('dark',theme==='dark')
   const scroll = document.querySelector('[data-page-bar]')?.nextElementSibling
   if (scroll) scroll.scrollTop = 0
   await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))
  },theme)
  await fits()
  assert.equal(await page.locator('h1').count(),1)
  if(process.env.STEVE_TEST_SCREENSHOTS) {
   await page.screenshot({path:`${process.env.STEVE_TEST_SCREENSHOTS}/me-${theme}-${width}.png`,animations:'disabled'})
   await page.locator('[data-fact-group="preferences"]').scrollIntoViewIfNeeded()
   await page.screenshot({path:`${process.env.STEVE_TEST_SCREENSHOTS}/me-${theme}-${width}-details.png`,animations:'disabled'})
   await page.locator('[data-address-facts]').scrollIntoViewIfNeeded()
  }
 }
 await page.locator('[data-original-note] summary').click();await page.getByText(contact.note,{exact:true}).waitFor()
 await page.goto(base+'/test/fixtures/people-management.html?proposal')
 await page.locator('[data-change-counts]').filter({hasText:'新增 1 条 · 修改 1 条 · 移除 1 条'}).waitFor()
 assert.equal(await page.locator('[data-word-diff]').count(),0)
 await page.locator('[data-long-change] summary').click();await page.locator('[data-word-diff] ins').first().waitFor();await fits()
 assert.deepEqual(errors,[])
 console.log('PASS: avatar type rejection/raw upload/removal, grouped facts, sources, candidate confirmation/rejection, inline names, folded original notes, six layouts, lazy word diff and field counts')
} finally { await browser.close() }

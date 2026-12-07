import assert from 'node:assert/strict'
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright')
const browser = await chromium.launch({ headless: true, executablePath: process.env.PLAYWRIGHT_EXECUTABLE, args: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'] })
const base = process.env.STEVE_TEST_WEB || 'http://127.0.0.1:5195'
const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 390, height: 844 } })
page.setDefaultTimeout(10000)

const errors = []; page.on('pageerror', e => errors.push(e.message))
let pending = Array.from({length: 125}, (_, i) => ({ id: 'p'+i, name: '用户'+i, label: '用户'+i, nameless: i < 120, aliases: [], rels: [], tags: [], accounts: 1, items: 0, kind: 'unconfirmed', org: null, avatar: null }))
let fail = true, orgFail = true, accounts = [
  { id:'fs1', system:{id:'feishu',name:'飞书',kind:'comm'}, kind:'personal', handle:'on_57d81faa093cd4bd01372f0f4cb0c665', handle_opaque:true, handles:[{handle:'on_57d81faa093cd4bd01372f0f4cb0c665',opaque:true,connection_id:null}], display_name:'', label:'同事', verified:true, source:'sync', source_label:'飞书通讯录', connection:null },
  { id:'fs2', system:{id:'feishu',name:'飞书',kind:'comm'}, kind:'personal', handle:'lark-1:id:888888', handle_opaque:true, handles:[{handle:'lark-1:id:888888',opaque:true,connection_id:null}], display_name:'同事', label:'同事', verified:true, source:'identify', source_label:'群聊', connection:null },
]
let org = { id: 'o1', name: '旧组织', name_state: 'workspace', name_reason: 'permission', name_scope: 'tenant:tenant:readonly', kind: 'self', domains: [], aliases: [], tags: [], note: '', attrs: [], people: [], revision: 1 }
let contact = { id:'c1', name:'同事', kind:'real', aliases:[], rels:[], tags:[], org:null, avatar:null, note:'', status:'active', visibility:'workspace', profile:{checked:1,next_check:null,source:'chat',fields:{name:{state:'known'},org:{state:'missing',reason:'pending'},title:{state:'missing',reason:'external'},email:{state:'missing',reason:'permission',scope:'contact:user.email:readonly'}}},jobs:[], attrs:[{ id:'a1', key:'address', label:'地址', value:'上海市浦东新区世纪大道 100 号 环球金融中心 52 层 5201 室', source_label:'手动', level:'conclusion', status:'confirmed' }], teams:[], merges:[], reports_to:[] }
let mergeProposals = [
  {
    id: 'mp_1',
    from: { id: 'p_from', name: 'Morgan', kind: 'real', aliases: [], rels: [], tags: [], accounts: 1, items: 0, org: null, avatar: null },
    from_card: { party_id: 'p_from', name: 'Morgan', email: 'morgan@example.test', handle: 'morgan@example.test', system_name: '邮件', avatar: { url: '/api/parties/p_from/avatar' } },
    into: { id: 'p_me', name: 'Morgan Taylor', kind: 'real', aliases: [], rels: ['me'], tags: [], accounts: 1, items: 0, org: { id: 'o1', name: '星图研发', dept: '核心架构', title: '负责人' }, avatar: null },
    into_card: { party_id: 'p_me', name: 'Morgan Taylor', org: '星图研发', dept: '核心架构', title: '负责人', email: 'morgan.taylor@starmap.example', handle: '@morgantaylor', system_name: '邮件', avatar: { url: '/api/parties/p_me/avatar' } },
    reason: { code: 'verified_self_handle', handle: 'morgan@example.test' },
    decision_id: 'dec_mp_1',
  },
  {
    id: 'mp_2',
    from: { id: 'p_lin_from', name: '林小北', kind: 'unconfirmed', aliases: [], rels: [], tags: [], accounts: 1, items: 0, org: { id: 'o_ft', name: '未来科技', dept: '增长部', title: '运营经理' }, avatar: null },
    from_card: { party_id: 'p_lin_from', name: '林小北', org: '未来科技', dept: '增长部', title: '运营经理', email: 'linxb@future-tech.example', system_name: '邮件', avatar: { url: '/api/parties/p_lin_from/avatar' } },
    into: { id: 'p_lin_into', name: '林小北', kind: 'real', aliases: [], rels: [], tags: [], accounts: 1, items: 0, org: { id: 'o_ft', name: '未来科技', dept: '基础平台', title: '高级工程师' }, avatar: null },
    into_card: { party_id: 'p_lin_into', name: '林小北', org: '未来科技', dept: '基础平台', title: '高级工程师', email: 'lin.xiaobei@future-tech.example', handle: '@linxiaobei', system_name: '邮件', avatar: { url: '/api/parties/p_lin_into/avatar' } },
    reason: { code: 'same_name_same_org', display_name: '林小北', org_name: '未来科技', contact_name: '林小北' },
    decision_id: 'dec_mp_2',
  },
]
const avatarSvg = '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" rx="32" fill="#3b82f6"/></svg>'
await page.route(`${base}/api/**`, async route => {
 const u = new URL(route.request().url())
 if (u.pathname.startsWith('/api/parties/') && u.pathname.endsWith('/avatar')) {
  return route.fulfill({ status: 200, contentType: 'image/svg+xml', body: avatarSvg })
 }
 let data = [], status = 200; const method = route.request().method(), body = method === 'PATCH' || method === 'POST' ? route.request().postDataJSON() : null
 if (u.pathname === '/api/merges') data = {proposals:mergeProposals,unconfirmed:pending}
 else if (u.pathname === '/api/decisions/dec_mp_2' && method === 'POST') {
  mergeProposals = mergeProposals.filter(x => x.id !== 'mp_2')
  data = { id: 'dec_mp_2', revision: 2, status: 'expired', kind: 'propose', subject_type: 'party_merge', result: { expired: true, reason: 'ambiguous_namesake' } }
 }
 else if (u.pathname.startsWith('/api/contacts/p') && method === 'PATCH') { const id = u.pathname.split('/').at(-1); if (id === 'p0' && fail) { status=500; data={error:'模拟失败'}; fail=false } else { pending=pending.filter(x=>x.id!==id); data={ok:true} } }
 else if (u.pathname === '/api/me/contact') data = contact
 else if (u.pathname === '/api/orgs/o1') { if(method==='PATCH') { if(orgFail) {orgFail=false; status=500; data={error:'模拟保存失败'} } else {assert.equal(body.kind,undefined); org={...org,...body}; data=org} } else data=org }
 else if (u.pathname === '/api/accounts') { if(method==='POST') {const created = {id:'a1',system:{id:'mail',name:'邮件',kind:'comm'},handle_opaque:false,display_name:'',source_label:'手动',...body}; accounts.push(created);contact.profile.fields.email={state:'known'};data=created} else data=accounts }
 else if (u.pathname === '/api/people/c1/holdings') data={accounts:[],responsible:[]}
 else if (u.pathname === '/api/orgs') data=[org]
 else if (u.pathname === '/api/contacts/c1') { if(method==='PATCH') contact={...contact,...body}; data=contact }
 else if (u.pathname === '/api/contacts/c1/jobs') {contact={...contact,jobs:[{...body,org_name:org.name,to:null}]};data=contact}
 return route.fulfill({status,contentType:'application/json',body:JSON.stringify(data)})
})
const fits = async () => assert.equal(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth),true)
try {
 await page.goto(base+'/test/fixtures/people-management.html'); await page.getByRole('button',{name:'全选筛选结果（125）'}).waitFor()
 await page.locator('[data-merge="mp_1"]').waitFor()
 const proposalReason = await page.locator('[data-merge="mp_1"] [data-merge-reason]').innerText()
 assert.ok(proposalReason.includes('连接验证的本人账号标识（morgan@example.test）与该联系人相同，需确认是否为同一人'), `unexpected ProposalCard reason: ${proposalReason}`)
 assert.ok(!proposalReason.includes('{') && !proposalReason.includes('verified_self_handle'), `ProposalCard leaked raw JSON/code: ${proposalReason}`)
 const sameNameCard = page.locator('[data-merge="mp_2"]')
 await sameNameCard.waitFor()
 const fromCardText = await sameNameCard.locator('[data-merge-side="from"]').innerText()
 const intoCardText = await sameNameCard.locator('[data-merge-side="into"]').innerText()
 assert.ok(fromCardText.includes('未来科技 · 增长部 · 运营经理') && fromCardText.includes('linxb@future-tech.example'), `from card missing distinguishing details: ${fromCardText}`)
 assert.ok(intoCardText.includes('未来科技 · 基础平台 · 高级工程师') && intoCardText.includes('lin.xiaobei@future-tech.example') && intoCardText.includes('@linxiaobei'), `into card missing distinguishing details: ${intoCardText}`)
 assert.equal(await sameNameCard.locator('[data-merge-side="from"] img').count(), 1)
 assert.equal(await sameNameCard.locator('[data-merge-side="into"] img').count(), 1)
 await fits()
 // Ambiguous-namesake race expiry on ProposalCard shows specific human message (never "已合并")
 await Promise.all([
  page.waitForResponse(r => r.url().endsWith('/api/decisions/dec_mp_2') && r.request().method() === 'POST'),
  sameNameCard.locator('[data-merge-yes]').click(),
 ])
 await page.locator('.ui-tsc__title', { hasText: '出现了另一个同名的人，这条建议已作废' }).waitFor()
 assert.equal(await page.getByText('已合并', { exact: false }).count(), 0)
 await page.getByLabel('联系人筛选',{exact:true}).click(); await page.getByRole('option',{name:'未知用户',exact:true}).click()
 await page.getByRole('button',{name:'全选筛选结果（120）'}).click()
 await page.getByRole('button',{name:'忽略所选（120）'}).click()
 await page.getByRole('alert').filter({hasText:'1 个操作失败'}).waitFor()
 assert.equal(pending.length,6)
 await page.getByRole('button',{name:'重试失败项',exact:true}).click()
 await page.getByText('没有匹配的联系人',{exact:true}).waitFor(); assert.equal(pending.length,5)
 await page.getByLabel('联系人筛选',{exact:true}).click(); await page.getByRole('option',{name:'全部',exact:true}).click()
 await page.getByRole('button',{name:'全选筛选结果（5）'}).click(); await page.getByRole('button',{name:'取消选择',exact:true}).click()
 assert.equal(await page.getByRole('button',{name:'忽略所选（0）'}).isDisabled(),true)
 await page.getByLabel('搜索待确认联系人').fill('no-match'); await page.getByText('没有匹配的联系人',{exact:true}).waitFor()
 await page.goto(base+'/test/fixtures/people-management.html?org'); await page.getByRole('button',{name:'编辑组织',exact:true}).click()
 assert.equal(await page.getByLabel('组织类型',{exact:true}).isDisabled(),true)
 await page.getByLabel('组织名称',{exact:true}).fill('新组织')
 const saveOrg = page.getByRole('button',{name:'保存',exact:true})
 await Promise.all([page.waitForResponse(r => r.url().endsWith('/api/orgs/o1') && r.request().method() === 'PATCH' && r.status() === 500), saveOrg.click()])
 await saveOrg.evaluate(el => new Promise(r => { const check = () => !el.disabled ? r() : requestAnimationFrame(check); check() }))
 assert.equal(await page.getByLabel('组织名称',{exact:true}).inputValue(),'新组织')
 await saveOrg.click(); await page.getByRole('heading',{name:'新组织',exact:true}).waitFor(); await fits()
 await page.goto(base+'/test/fixtures/people-management.html?contact'); await page.getByText('职位：飞书不向应用提供外部联系人的此项资料',{exact:true}).waitFor(); assert.equal(await page.getByText('资料完整性').count(),0); await page.getByRole('button',{name:'编辑资料',exact:true}).click()
 await page.getByLabel('名字',{exact:true}).fill('新名字'); await page.getByRole('button',{name:'保存',exact:true}).click(); await page.getByRole('heading',{name:'新名字',exact:true}).waitFor()
 await page.getByRole('button',{name:'补充组织',exact:true}).click(); await page.getByLabel('任职组织').click(); await page.getByRole('option',{name:'新组织',exact:true}).click(); await page.getByLabel('部门',{exact:true}).fill('研发部'); await page.getByLabel('职位',{exact:true}).fill('工程师'); await page.getByRole('button',{name:'保存',exact:true}).click(); await page.locator('[data-fact=org]').getByText('新组织',{exact:true}).waitFor(); await page.locator('[data-fact=title]').getByText('研发部 · 工程师',{exact:true}).waitFor(); await fits()
 await page.getByRole('button',{name:'补充邮箱',exact:true}).click(); await page.getByLabel('修改 邮箱').fill('colleague@example.com'); await page.keyboard.press('Enter'); await page.locator('[data-fact=email]').getByText('colleague@example.com',{exact:true}).waitFor(); assert.equal(contact.profile.fields.email.state,'known'); await fits()
 /* a long value wraps in its own column on a phone: never squeezed to a character per line */
 const values = await page.locator('[data-attr] [data-value]').evaluateAll((xs) => xs.map((x) => x.getBoundingClientRect().width))
 assert.ok(values.length > 0, 'the contact shows its details'); for (const w of values) assert.ok(w > 120, `detail value squeezed to ${w}px at 390px`)
 // Contact assets tab merges multiple Feishu handles into one readable row and keeps raw IDs in the drawer
 await page.locator('[data-contact-tabs]').getByText('关联账号与资产').click()
 await page.locator('[data-linked-identity="feishu"]').waitFor()
 assert.equal(await page.locator('[data-linked-identity="feishu"]').count(), 1)
 const linkedText = await page.locator('[data-linked]').innerText()
 assert.ok(!linkedText.includes('lark-1:id:') && !linkedText.includes('on_57d81faa'), `linked accounts leaked raw ID: ${linkedText}`)
 await page.locator('[data-linked-identity="feishu"]').click()
 await page.locator('[data-identity-sheet="feishu"]').waitFor()
 await page.locator('[data-identity-handle-row="lark-1:id:888888"]').waitFor()
 await page.locator('[data-identity-handle-row="on_57d81faa093cd4bd01372f0f4cb0c665"]').waitFor()
 await page.keyboard.press('Escape')
 await page.locator('[data-identity-sheet="feishu"]').waitFor({ state: 'detached' })
 await page.setViewportSize({width:1280,height:900}); await fits()
 // Render typed party_merge decision card (DecisionCard + PeopleDecisionBody) at desktop & mobile widths.
 await page.goto(base+'/test/fixtures/people-management.html?merge-decision')
 const mergeCard = page.locator('[data-decision="propose"]')
 await mergeCard.waitFor()
 const cardText = await mergeCard.innerText()
 assert.ok(cardText.includes('linxb@future-tech.example 可能是 林小北'), `unexpected party_merge card headline: ${cardText}`)
 const decFromText = await mergeCard.locator('[data-merge-cards] [data-merge-side="from"]').innerText()
 const decIntoText = await mergeCard.locator('[data-merge-cards] [data-merge-side="into"]').innerText()
 assert.ok(decFromText.includes('未来科技 · 增长部 · 运营经理') && decFromText.includes('linxb@future-tech.example'), `decision from card missing details: ${decFromText}`)
 assert.ok(decIntoText.includes('未来科技 · 基础平台 · 高级工程师') && decIntoText.includes('lin.xiaobei@future-tech.example') && decIntoText.includes('@linxiaobei'), `decision into card missing details: ${decIntoText}`)
 assert.equal(await mergeCard.locator('[data-merge-cards] img').count(), 2)
 const decReason = await mergeCard.locator('[data-merge-reason]').innerText()
 assert.ok(decReason.includes('林小北 的邮箱域名属于 未来科技，和 林小北 同名同组织'), `unexpected PeopleDecisionBody reason: ${decReason}`)
 assert.ok(!decReason.includes('{') && !decReason.includes('me_name_and_domain') && !decReason.includes('same_name_same_org'), `PeopleDecisionBody leaked raw JSON/code: ${decReason}`)
 assert.equal(await mergeCard.locator('[data-merge-yes]').isVisible(), true)
 assert.equal(await mergeCard.locator('[data-merge-no]').isVisible(), true)
 await fits()
 await page.setViewportSize({width:390,height:844}); await fits()
 // Ambiguous-namesake race expiry on Inbox party_merge DecisionCard shows specific human message (not generic "已过期" / "已合并")
 await Promise.all([
  page.waitForResponse(r => r.url().endsWith('/api/decisions/dec_mp_2') && r.request().method() === 'POST'),
  mergeCard.locator('[data-merge-yes]').click(),
 ])
 await page.locator('.ui-tsc__title', { hasText: '出现了另一个同名的人，这条建议已作废' }).waitFor()
 assert.equal(await page.getByText('已合并', { exact: false }).count(), 0)
 assert.equal(await page.getByText('已过期', { exact: true }).count(), 0)
 assert.deepEqual(errors,[]); console.log('PASS: 125 contacts, typed ProposalCard + PeopleDecisionBody, expired ambiguous feedback, filtered selection, partial failure/retry, zero results, org save retry/self kind, contact edit/jobs, 390px/1280px layout')
} catch(e) { console.error(await page.locator("body").innerText(),errors); throw e } finally {await browser.close()}

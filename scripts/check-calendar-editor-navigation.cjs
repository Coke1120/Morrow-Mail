// Runs inside the real Electron page-navigation fixture with isolated synthetic IPC.
const assert = require('node:assert/strict');

module.exports = async ({ accounts, calls, ok, routes, run, waitFor, key, insertText }) => {
  const checked = ['work', 'home'];
  const calendars = [
    { id: 'work', name: 'Work', primary: true },
    { id: 'home', name: 'Home' },
    { id: 'unused', name: 'Unchecked calendar' },
  ];
  function fixtureEvent(calendarId, id, title, from, until, extra = {}) {
    return { calendarId, id, title, start: new Date('2027-02-18T' + from).toISOString(),
      end: new Date('2027-02-18T' + until).toISOString(), allDay: false, ...extra };
  }
  const events = [
    fixtureEvent('work', 'handover', 'Site handover', '10:00', '11:00'),
    fixtureEvent('home', 'appointment', 'Family appointment', '18:30', '19:30'),
    fixtureEvent('work', 'free', 'Free desk hold', '11:00', '12:00', { blocksAvailability: false }),
    fixtureEvent('unused', 'private', 'Unchecked event', '11:00', '12:00'),
    { calendarId: 'home', id: 'all-day', title: 'Day away', start: '2027-02-19', end: '2027-02-20', allDay: true },
  ];
  let partial = false;
  routes.set('calendar:status', () => ok({ google: true }));
  routes.set('calendar:list', request => ok({
    ...request, api: true, calendarIds: checked, calendars, truncated: false,
    ...(partial ? { incompleteCalendarIds: ['work'] } : {}),
    events: new Date(request.timeMin).getMonth() === 1 ? events : [],
  }));
  await run(`state.accounts=${JSON.stringify(accounts.map(account => ({ ...account, bodyEpoch: 1 })))};state.accountId=state.calendarAccountId='box-0';
    state.calendarCursor=new Date(2026,11,1);
    saveCalendarChecks('box-0',['work','home']);$('rail-calendar').click()`);
  await waitFor(`!$('calendar-layout').hidden && ! $('calendar-panel').hasAttribute('aria-busy') && state.calendarPayload?.timeMin`);
  const lists = () => calls.filter(item => item.channel === 'calendar:list').map(item => item.payload);
  const focus = () => run('document.activeElement.dataset.day || document.activeElement.id');
  const openDate = async () => {
    await run("$('calendar-go-to-date').focus()");
    await key('RETURN');
    await waitFor("$('calendar-date-dialog').open");
    assert.equal(await focus(), 'calendar-date-value');
  };
  async function enterDate(value) {
    await run("$('calendar-date-value').select()");
    await insertText(value);
    await key('RETURN');
  }
  await openDate();
  await enterDate('2027-02-30');
  assert.equal(await run("$('calendar-date-value').getAttribute('aria-invalid')"), 'true');
  assert.match(await run("$('calendar-date-error').textContent"), /valid date/);
  assert.equal(lists().length, 1);
  await key('ESC');
  await waitFor("!$('calendar-date-dialog').open");
  assert.equal(await focus(), 'calendar-go-to-date');
  assert.equal(await run('state.calendarCursor.getMonth()'), 11);

  await openDate();
  await enterDate('2027-02-18');
  await waitFor("document.activeElement.dataset.day === '18'");
  assert.equal(lists().length, 2, 'one ordinary target-month load');
  assert.deepEqual(lists()[1], { accountId: 'box-0', calendarIds: checked, includeCoverage: true,
    timeMin: new Date(2027, 1, 1).toISOString(), timeMax: new Date(2027, 2, 1).toISOString() });
  assert.deepEqual(await run("Array.from($('calendar-list').querySelectorAll('input:checked'), item => item.value)"), checked);
  assert.equal(await run('state.calendarFocusDay'), '2027-02-18');

  const status = () => run("$('calendar-overlap-status').textContent");
  const times = (start, end) => run(`for (const [id,value] of [['calendar-start',${JSON.stringify(start)}],['calendar-end',${JSON.stringify(end)}]]) {
    $(id).value=value; $(id).dispatchEvent(new Event('input',{bubbles:true}));
  } null`);
  const cancel = async () => {
    await run("$('calendar-cancel').click()");
    await waitFor("!$('calendar-event-dialog').open");
  };
  await run("$('calendar-add').click();$('calendar-event-title').value='Installer visit'");
  await times('2027-02-18T10:30', '2027-02-18T11:30');
  assert.match(await status(), /Work: Site handover/);
  assert.doesNotMatch(await status(), /Free desk hold|Unchecked event|incomplete/);
  await times('2027-02-18T11:00', '2027-02-18T12:00');
  assert.match(await status(), /^No overlaps/, 'adjacent, free and unchecked events are ignored');
  await times('2027-02-19T11:00', '2027-02-19T12:00');
  assert.match(await status(), /Home: Day away/);
  await times('2027-02-20T00:00', '2027-02-20T01:00');
  assert.match(await status(), /^No overlaps/, 'all-day end is exclusive');
  await times('2027-03-01T10:00', '2027-03-01T11:00');
  assert.match(await status(), /^Coverage is incomplete/);
  assert.equal(await run("$('calendar-event-title').value"), 'Installer visit');
  assert.equal(lists().length, 2, 'editing never fetches another range');
  await cancel();

  await run(`document.querySelector('[data-event-id="handover"]').dispatchEvent(new MouseEvent('dblclick',{bubbles:true}))`);
  assert.match(await status(), /^No overlaps/, 'an edited event does not conflict with itself');
  await cancel();

  partial = true;
  await run('loadCalendar({fresh:true})');
  await run("$('calendar-add').click();$('calendar-event-title').value='Choir rehearsal'");
  await times('2027-02-18T19:00', '2027-02-18T20:00');
  assert.match(await status(), /Home: Family appointment.*Coverage is incomplete/);
  assert.equal(await run("$('calendar-start').value"), '2027-02-18T19:00', 'conflict never changes the proposed time');
  assert.equal(await run("$('calendar-save').disabled"), false, 'a conflict does not block explicit Save');
  await cancel();
  assert.deepEqual(calls.filter(({ channel }) => /^calendar:(createEvent|updateEvent|deleteEvent)$/.test(channel)), []);

  const beforeLeap = lists().length;
  await openDate();
  await enterDate('2028-02-29');
  await waitFor("document.activeElement.dataset.day === '29'");
  assert.equal(lists().length, beforeLeap + 1);
  assert.equal(await run('state.calendarFocusDay'), '2028-02-29');
  await openDate();
  await enterDate('2028-02-28');
  await waitFor("document.activeElement.dataset.day === '28'");
  assert.equal(lists().length, beforeLeap + 1, 'jumping within the visible month performs no IPC');

  await run("$('rail-shortcuts').click()");
  await waitFor("!$('features-panel').hidden");
  assert.match(await run("$('features-catalog').textContent"), /Check calendar overlaps while editing/);
  assert.match(await run("$('features-catalog').textContent"), /Go directly to a calendar date/);
  console.log('CALENDAR_EDITOR_NAVIGATION_OK: installer and choir; covered, incomplete and out-of-range data; keyboard jump, leap date and focus; no writes');
};

import type { PropsWithChildren } from 'hono/jsx';

import { chosenFirst, type Download, type Platform, PLATFORM_NAMES } from '@tessera/ui/downloads';

import type { Invite, Person, User } from './store.ts';

export const CSS = `
@font-face{font-family:'Instrument Sans';src:url(/assets/instrument-sans.woff2) format('woff2');font-weight:400 700;font-display:swap}
@font-face{font-family:'Instrument Serif';src:url(/assets/instrument-serif.woff2) format('woff2');font-weight:400;font-display:swap}
:root{color-scheme:dark;--petrol:#003648;--mist:#dcebef;--mist-press:#c5d8dd;--t1:#dcebef;--t2:#96b1ba;--ink:#05070c;--teal:#18849a;
--line:rgba(220,235,239,.16);--field:rgba(220,235,239,.38);--field-hover:rgba(220,235,239,.5);--well:rgba(5,7,12,.18);
--serif:'Instrument Serif','Times New Roman',serif;--sans:'Instrument Sans',-apple-system,'Segoe UI',Helvetica,Arial,sans-serif}
*,*::before,*::after{box-sizing:border-box;margin:0}
body{min-height:100svh;background:var(--petrol);color:var(--t1);font:16px/1.55 var(--sans);-webkit-font-smoothing:antialiased;font-synthesis:none}
a{color:inherit;text-decoration:underline;text-decoration-color:var(--field);text-underline-offset:.22em;text-decoration-thickness:1px}
a:hover{text-decoration-color:var(--t1)}
::selection{background:rgba(24,132,154,.6)}
:focus-visible{outline:2px solid var(--teal);outline-offset:2px}
.top{display:flex;justify-content:space-between;align-items:center;gap:24px;padding:24px clamp(20px,4vw,48px)}
.top .brand{display:block;padding:4px 0}
.top img{display:block;height:26px;width:auto}
.who{display:flex;align-items:center;gap:20px;color:var(--t2);font-size:14px;min-width:0}
.who .email{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.who form{display:contents}
.plain{background:none;border:0;padding:0;font:inherit;color:inherit;cursor:pointer;text-decoration:underline;text-decoration-color:var(--field);text-underline-offset:.22em}
.plain:hover{color:var(--t1);text-decoration-color:var(--t1)}
main{width:100%;max-width:36rem;margin:0 auto;padding:clamp(32px,8vh,96px) 20px 96px}
main.wide{max-width:1360px;padding-inline:clamp(20px,4vw,48px)}
h1{font:400 clamp(2.5rem,1.7rem + 3vw,3.75rem)/1 var(--serif);letter-spacing:-.008em;margin-bottom:20px;text-wrap:balance}
.wide h1{font-size:clamp(2rem,1.6rem + 1.4vw,2.75rem);margin-bottom:28px}
.lede{color:var(--t2);font-size:17px;margin-bottom:40px;text-wrap:pretty}
.lede strong{color:var(--t1);font-weight:500}
.field{display:grid;gap:8px}
.label{font-weight:500;font-size:15px}
.hint{color:var(--t2);font-size:14px}
.problem{font-size:14px;font-weight:500}
input[type=text],input[type=email]{width:100%;height:48px;padding:0 14px;background:var(--well);color:var(--t1);border:1px solid var(--field);border-radius:0;font:inherit}
input[type=text]:hover,input[type=email]:hover{border-color:var(--field-hover)}
input[type=text][aria-invalid=true],input[type=email][aria-invalid=true]{border-color:var(--t1)}
input::placeholder{color:var(--t2);opacity:.75}
.btn{display:inline-flex;align-items:center;justify-content:center;height:52px;padding:0 26px;background:var(--mist);color:var(--ink);border:1px solid var(--mist);font:600 16px/1 var(--sans);text-decoration:none;cursor:pointer;white-space:nowrap;transition:background-color 120ms linear,transform 120ms cubic-bezier(.23,1,.32,1)}
.btn:hover{background:#eef6f8}
.btn:active{background:var(--mist-press);transform:scale(.98)}
.btn-s{height:34px;padding:0 14px;font-size:14px}
.btn-field{height:48px}
.btn-quiet{background:transparent;color:var(--t1);border-color:var(--field)}
.btn-quiet:hover{background:transparent;border-color:var(--field-hover)}
.btn-quiet:active{background:transparent}
.foot{margin-top:48px;color:var(--t2);font-size:14px}
.downloads{display:grid;gap:32px;margin-bottom:40px}
.download{display:grid;gap:12px;justify-items:start}
.meta{color:var(--t2);font-size:14px}
.note{color:var(--t2);max-width:34rem}
.first-open{display:grid;gap:12px}
.first-open ol{display:grid;gap:8px;padding-left:1.25em}
.table{overflow-x:auto}
table{width:100%;border-collapse:collapse;font-size:14px;line-height:1.45}
th{text-align:left;font-weight:500;color:var(--t2);padding:12px 12px 12px 0;border-bottom:1px solid var(--line);white-space:nowrap}
td{padding:16px 12px 16px 0;border-bottom:1px solid var(--line);vertical-align:top}
td .sub{display:block;color:var(--t2)}
td.trading{max-width:22rem}
.num{font-variant-numeric:tabular-nums;white-space:nowrap}
.invite{max-width:44rem;display:grid;gap:24px;margin-bottom:40px}
.invite-row{display:flex;gap:8px;align-items:flex-start}
.invite-row input{flex:1;min-width:0}
.waiting{display:grid;gap:4px}
.waiting ul{list-style:none;padding:0;display:grid}
.waiting li{display:grid;grid-template-columns:minmax(0,1fr) auto;align-items:center;gap:8px 16px;padding:12px 0;border-bottom:1px solid var(--line)}
.waiting .person{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.waiting .person .sub{display:inline;margin-left:12px;color:var(--t2)}
.waiting input{grid-column:1/-1;height:36px;font-size:14px;color:var(--t2)}
.actions{display:flex;flex-wrap:wrap;gap:8px;margin-top:10px}
.empty{padding:48px 0;color:var(--t2)}
@media (prefers-reduced-motion:reduce){*{transition-duration:.01ms!important}}
`;

export interface Chrome {
  title: string;
  siteUrl: string;
  signedIn?: { user: User; csrf: string };
  here?: 'apply' | 'admin';
  wide?: boolean;
}

export function Layout(props: PropsWithChildren<Chrome>) {
  const { title, siteUrl, signedIn, here, wide, children } = props;
  return (
    <html lang="en">
      <head>
        <meta charset="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <meta name="robots" content="noindex" />
        <meta name="theme-color" content="#003648" />
        <title>{`${title} · Tessera`}</title>
        <link rel="icon" href={`${siteUrl}/favicon.svg`} type="image/svg+xml" />
        <link rel="preload" href="/assets/instrument-sans.woff2" as="font" type="font/woff2" crossorigin="anonymous" />
        <style dangerouslySetInnerHTML={{ __html: CSS }} />
      </head>
      <body>
        <header class="top">
          <a class="brand" href={siteUrl} aria-label="Tessera">
            <img src="/assets/wordmark.svg" alt="" width="84" height="26" />
          </a>
          {signedIn === undefined ? null : (
            <div class="who">
              <span class="email">{signedIn.user.email}</span>
              {signedIn.user.role !== 'admin' || here === undefined ? null : here === 'admin' ? (
                <a href="/apply">Download</a>
              ) : (
                <a href="/admin">Admin</a>
              )}
              <form method="post" action="/auth/sign-out">
                <input type="hidden" name="csrf" value={signedIn.csrf} />
                <button class="plain" type="submit">
                  Sign out
                </button>
              </form>
            </div>
          )}
        </header>
        <main class={wide === true ? 'wide' : undefined}>{children}</main>
      </body>
    </html>
  );
}

export function Downloads(props: {
  user: User;
  platform: Platform | null;
  downloads: readonly Download[];
  siteUrl: string;
}) {
  const { user, platform, downloads, siteUrl } = props;
  const missing = platform !== null && !downloads.some((d) => d.platform === platform) ? platform : null;
  const steps = (d: Download) => platform === null || missing !== null || d.platform === platform;
  return (
    <>
      <h1>You're in.</h1>
      {downloads.length === 0 ? (
        <p class="lede">
          Tessera is a free, open-source alpha. Download it from <a href={`${siteUrl}/download`}>the download page</a>{' '}
          and sign in with <strong>{user.email}</strong>.
        </p>
      ) : (
        <>
          <p class="lede">
            Tessera is a free, open-source alpha. Download it and sign in with <strong>{user.email}</strong>.
          </p>
          <div class="downloads">
            {chosenFirst(downloads, platform).map((d) => (
              <div class="download">
                <a class="btn" href={d.url}>
                  Download for {PLATFORM_NAMES[d.platform]}
                </a>
                <p class="meta">{d.meta}</p>
                {steps(d) ? (
                  <div class="note first-open">
                    <p>{d.firstOpen.intro}</p>
                    <ol>
                      {d.firstOpen.steps.map((step) => (
                        <li>{step}</li>
                      ))}
                    </ol>
                    {d.firstOpen.alternative === undefined ? null : <p>{d.firstOpen.alternative}</p>}
                  </div>
                ) : null}
              </div>
            ))}
          </div>
          {missing === null ? null : <p class="note">Tessera for {PLATFORM_NAMES[missing]} is not out yet.</p>}
          <p class="foot">
            <a href={`${siteUrl}/download`}>Install steps</a>
          </p>
        </>
      )}
    </>
  );
}

export function Notice(props: { title: string; text: string; action?: { href: string; label: string } }) {
  const { title, text, action } = props;
  return (
    <>
      <h1>{title}</h1>
      <p class="lede">{text}</p>
      {action === undefined ? null : (
        <a class="btn" href={action.href}>
          {action.label}
        </a>
      )}
    </>
  );
}

export interface InviteForm {
  value: string;
  problem: string | null;
}

export function Admin(props: {
  people: readonly Person[];
  csrf: string;
  staleBefore: Date;
  invites: readonly Invite[];
  origin: string;
  invite: InviteForm;
}) {
  const { people, csrf, staleBefore, invites, origin, invite } = props;
  return (
    <>
      <h1>People</h1>
      <Invites invites={invites} origin={origin} form={invite} csrf={csrf} />
      {people.length === 0 ? (
        <p class="empty">No one here yet.</p>
      ) : (
        <div class="table">
          <table>
            <thead>
              <tr>
                <th scope="col">Person</th>
                <th scope="col">Prop firm</th>
                <th scope="col">Platform</th>
                <th scope="col">How they trade</th>
                <th scope="col">Joined</th>
                <th scope="col">Last opened the app</th>
                <th scope="col">How they came in</th>
              </tr>
            </thead>
            <tbody>
              {people.map((p) => (
                <Row person={p} csrf={csrf} staleBefore={staleBefore} />
              ))}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}

function Invites(props: { invites: readonly Invite[]; origin: string; form: InviteForm; csrf: string }) {
  const { invites, origin, form, csrf } = props;
  return (
    <section class="invite" aria-label="Invites">
      <form class="field" method="post" action="/admin/invites" novalidate>
        <input type="hidden" name="csrf" value={csrf} />
        <label class="label" for="invite-email">
          Invite someone
        </label>
        <div class="invite-row">
          <input
            type="email"
            id="invite-email"
            name="email"
            value={form.value}
            placeholder="Their email"
            autocomplete="off"
            required
            aria-invalid={form.problem === null ? undefined : 'true'}
            aria-describedby={form.problem === null ? 'invite-hint' : 'invite-problem invite-hint'}
          />
          <button class="btn btn-field" type="submit">
            Invite
          </button>
        </div>
        {form.problem === null ? null : (
          <p class="problem" id="invite-problem">
            {form.problem}
          </p>
        )}
        <p class="hint" id="invite-hint">
          The link signs them in and emails them the download. Send it to them.
        </p>
      </form>
      {invites.length === 0 ? null : (
        <div class="waiting">
          <h2 class="label">Waiting to sign in</h2>
          <ul>
            {invites.map((invite) => (
              <li>
                <span class="person">
                  {invite.email}
                  <span class="sub">Invited {day(invite.createdAt)}</span>
                </span>
                <form method="post" action={`/admin/invites/${invite.token}/revoke`}>
                  <input type="hidden" name="csrf" value={csrf} />
                  <button class="btn btn-s btn-quiet" type="submit">
                    Revoke
                  </button>
                </form>
                <input
                  type="text"
                  readonly
                  value={`${origin}/invite/${invite.token}`}
                  aria-label={`Invite link for ${invite.email}`}
                />
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}

function Row(props: { person: Person; csrf: string; staleBefore: Date }) {
  const { person: p, csrf, staleBefore } = props;
  const app = p.application;
  const platform = app?.platform ?? null;
  const checkin = p.lastCheckin;
  return (
    <tr>
      <td>
        {p.user.name ?? p.user.email}
        {p.user.name === null ? null : <span class="sub">{p.user.email}</span>}
      </td>
      <td>{app?.propFirm ?? '—'}</td>
      <td>{platform === null ? '—' : PLATFORM_NAMES[platform]}</td>
      <td class="trading">{app?.trading ?? '—'}</td>
      <td class="num">{day(p.joinedAt)}</td>
      <td>
        {checkin === null ? (
          <span class="sub">Never</span>
        ) : (
          <>
            <span class="num">{moment(checkin.at)}</span>
            <span class="sub">{[checkin.appVersion, checkin.platform, checkin.channel].join(' · ')}</span>
          </>
        )}
      </td>
      <td>
        <CameIn person={p} />
        <ApprovalEmail person={p} csrf={csrf} staleBefore={staleBefore} />
      </td>
    </tr>
  );
}

function CameIn(props: { person: Person }) {
  const { person: p } = props;
  if (p.invitedAt !== null) return <>{`Invited ${day(p.invitedAt)}`}</>;
  const decided = p.application?.decidedAt ?? null;
  if (p.application?.status === 'approved') return <>{decided === null ? 'Approved' : `Approved ${day(decided)}`}</>;
  return <>Signed up</>;
}

function ApprovalEmail(props: { person: Person; csrf: string; staleBefore: Date }) {
  const { person: p, csrf, staleBefore } = props;
  const email = p.approvalEmail;
  if (email === null) return null;
  const failed = email.state === 'failed' || (email.state === 'sending' && new Date(email.at) < staleBefore);
  if (!failed) return <span class="sub">{email.state === 'sent' ? `Emailed ${day(email.at)}` : 'Sending email'}</span>;
  return (
    <>
      <span class="sub">{email.error === null ? 'Email failed' : `Email failed: ${email.error}`}</span>
      <div class="actions">
        <form method="post" action={`/admin/users/${p.user.id}/resend`}>
          <input type="hidden" name="csrf" value={csrf} />
          <button class="btn btn-s btn-quiet" type="submit">
            Resend email
          </button>
        </form>
      </div>
    </>
  );
}

const DAY = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' });
const MOMENT = new Intl.DateTimeFormat('en-GB', {
  day: 'numeric',
  month: 'short',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
  timeZone: 'UTC',
});

function day(iso: string): string {
  return DAY.format(new Date(iso));
}

function moment(iso: string): string {
  return `${MOMENT.format(new Date(iso))} UTC`;
}

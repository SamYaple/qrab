# How changes reach main on GitHub

Every change to `main` in qrab and qrab-qapi goes through a pull request,
and a maintainer lands it by fast-forwarding `main` to the pull request's
head. GitHub rulesets enforce what GitHub can, and the maintainers' landing
helper checks the rest before it pushes.

## The path of a change

1. **Fork, branch and sign off.** Make the change on a branch of your fork;
   the repository itself holds only `main`. Sign off every commit with
   `git commit -s`, which certifies the [Developer Certificate of
   Origin](https://developercertificate.org/). Signing commits is optional;
   see [CONTRIBUTING.md](../CONTRIBUTING.md#signing-commits).
2. **Open a pull request** against `main`.
3. **Pass the required checks.** `fmt`, `clippy`, `test` and `cargo-deny`
   from the `ci` workflow (qrab-qapi adds `check-qapi`) and `DCO` must pass
   on the pull request's latest commit, and the branch must be up to date
   with `main`. Each repository's CONTRIBUTING.md shows how to run the same
   checks locally.
4. **Get a code owner's approval.** A maintainer listed in
   [.github/CODEOWNERS](../.github/CODEOWNERS) approves the latest push, and
   every review thread is resolved.
5. **Landing.** The landing helper checks the approval, the checks, the
   signatures, the sign-offs and that the head is a fast-forward of `main`.
   It then pushes the head to `main` over SSH, authenticated by the
   maintainer's hardware security key. GitHub marks the pull request merged,
   and the commits keep their SHAs.

Each landing moves `main`, so an open pull request has to be rebased onto
the new `main` before it can land, and the new head needs a fresh approval.
Nobody but its author pushes to a contributor's branch. When a
contributor's pull request has fallen behind, a maintainer may land its
commits rebased onto `main` in a pull request of their own; the maintainer
becomes the committer of those commits and signs them, and the original
pull request is closed with a link to the new one.

## What GitHub enforces

The rulesets apply to everyone; only where a bypass is named does anyone
get past them.

- **`main-integrity`**, on `main`, no bypass: linear history, no force
  push, no deletion.
- **`main-review-gate`**, on `main`: only the bypass actor can update
  `main`, so nobody else can merge a pull request, by button or API. A pull
  request needs an approving review from a code owner for its latest push,
  by someone other than whoever pushed it; a new push dismisses earlier
  approvals. Every review thread must be resolved, and the required checks
  must pass on a branch that is up to date with `main`. Each check is pinned
  to the app that reports it, so no other app and no hand-posted status can
  satisfy it. The bypass actor is the repository admin role, which the
  maintainers hold: it carries the landing push.
- **`fork-only`**, on every branch but `main`, no bypass: no branch can be
  created, so every change comes from a fork, the maintainers' and the
  bot's included.
- **`release-tags-integrity`**, on release tags, no bypass: a tag must point
  at a signed commit and can never be moved or deleted. **`release-tags`**:
  only the repository admin role can create one. The release tags are `v*`,
  and in qrab-qapi also each crate's `<package>-v<version>`.

## Signatures

The coding agents commit under a maintainer's name, so a name on a commit
does not show that the maintainer stood behind it. A signature by the
maintainer's security key does: it takes a physical touch, which no agent
can give. The landing helper requires that signature, which GitHub must also
show as verified, on:

- every commit with that maintainer as author or committer;
- every commit of a pull request that an app opened, whatever its author,
  since an app can write any name into a commit.

Every other commit lands exactly as its author pushed it: unsigned, or with
a signature that GitHub verifies. A signature GitHub cannot verify stops the
landing. What vouches for these commits is their author's DCO sign-off and a
code owner's approval of the pull request's head, whose SHA covers every
commit below it.

GitHub's own "require signed commits" rule is not used on `main`: it cannot
limit which keys count, it accepts the signature GitHub puts on a web edit,
and it would refuse unsigned contributions. Release commits are the
maintainers' own and signed, as the release-tag rules require.

## Why fast-forward

A fast-forward puts the reviewed commits on `main` unchanged: the same SHAs,
authors, sign-offs and signatures, so `main` holds exactly what was reviewed
and tested. GitHub's merge methods each rewrite something. A rebase merge
makes new commits with GitHub as the committer and without their
signatures; a squash merge replaces the commits with one of GitHub's, which
on a bot's pull request names the bot as author; a merge commit breaks the
linear history. GitHub has no fast-forward merge button, so the merge
buttons are not used.

## Threat model

The goal is that no automation, compromised or misbehaving, can put a change
on `main`, and that every change on `main` is one a human maintainer
deliberately approved and landed.

- **Agents hold no owner credentials.** They authenticate only as the
  `qrab-dev-agent[bot]` GitHub App, with Contents, Pull requests and
  Workflows write and no Administration permission, so they cannot change
  the rulesets or the repository settings. Owner actions, such as applying
  the rulesets, happen in an attended session with a short-lived owner
  token that is revoked afterwards.
- **The bot only proposes.** It pushes to its fork and opens pull requests.
  It does not hold the admin role, so it cannot move `main`, and it holds no
  maintainer key, so the landing helper refuses its commits until the
  maintainer has signed them.
- **Landing takes the maintainer's hardware security key**: a touch to sign
  each maintainer or agent commit before it is pushed for review, and one to
  authenticate the push to `main`. The key cannot be used without someone
  physically present, so an attacker or an agent on the maintainer's host
  can at most ask for a touch.
- **The checks run twice.** GitHub's rulesets and the landing helper check
  independently: the bypass that the fast-forward needs is backed by the
  helper refusing to push a head that is unapproved, red, wrongly signed or
  not a fast-forward.
- **Residual risks.** A maintainer who approves a change without reading it,
  or touches the key for a push they did not intend, defeats the gate; the
  review is the human part. The admin role can push to `main` without the
  landing helper, with only `main-integrity` to stop it. An owner token left
  unrevoked would let its holder change the rules, which is why it is
  short-lived.

## Reviewing agent-authored changes

Much of qrab is written by coding agents. An agent's pull request takes the
same path as any other: a human code owner reads and approves it, the
required checks pass, and a maintainer lands it. GitHub never lets an author
approve their own pull request, so the agents' separate identity is also
what lets a human approve their work.

Automated reviewers, including agent reviewers that check a branch before
it is pushed, may post advisory comments on the public pull request. They
are never code owners, so agents never approve agents, and no automated
verdict replaces the human approval.

Every change on `main` carries a visible human approval, and every landing a
touch of a hardware key. The cost is the maintainers' review time and the
touches, which limit throughput.

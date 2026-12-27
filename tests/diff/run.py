#!/usr/bin/env python3
"""Runs the same commands through notmuch and notmuchmore and compares them.

    NOTMUCH_REF=/path/to/notmuch tests/diff/run.py [--mail DIR] [-v]

Without --mail it builds a small corpus that covers the rules in the spec.
With --mail it uses a copy of DIR (hard links; nothing in DIR is changed) and
only the commands that make sense for any mail. allowed.json lists intended
differences with the exact output we should give; anything else fails.
"""
import argparse, hashlib, json, os, re, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
OURS = os.path.join(HERE, "../../target/release/notmuchmore")

CONFIG = """[database]
path={root}
[user]
name=Me Myself
primary_email=me@example.org
other_email=alias@example.org;third@example.org
[new]
tags=unread;inbox;
ignore=.git;/.*[.]skip$/
[search]
exclude_tags=deleted;spam;
[maildir]
synchronize_flags={sync}
[index]
header.List=List-Id
[query]
mine=tag:inbox and from:alice
nested=query:mine or wizard
[squery]
both=(macro (t s) (and (tag ,t) (subject ,s)))
plain=(tag inbox)
"""


def build(root):
    """Writes the synthetic corpus. Every message has its own date, or none, so
    that the order of results is defined and can be compared."""
    count = [0]

    def m(path, *lines):
        text = [l for l in lines if isinstance(l, str)]
        head = lines.index("") if "" in lines else 0
        if head and path not in ("mh/sub/2", "mh/mbox2") and not any(l.startswith("Date:") for l in text):
            count[0] += 1
            date = "Date: Sat, 10 Oct 2026 %02d:%02d:00 +0000" % divmod(count[0], 60)
            lines = (*lines[:head], date, *lines[head:])
        full = os.path.join(root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as f:
            f.write(b"\n".join(l if isinstance(l, bytes) else l.encode() for l in lines) + b"\n")

    for d in ("INBOX/cur", "INBOX/new", "INBOX/tmp", "arch/cur", "arch/new"):
        os.makedirs(os.path.join(root, d))
    dt = "Date: Tue, 0%d Dec 2026 10:00:00 +0000"
    alice, me = "From: Alice Smith <alice@example.com>", "To: me@example.org"
    m("INBOX/cur/a1:2,S", alice, me, "Cc: Bob <bob@example.net>", "Subject: Running detailed plans", dt % 1,
      "Message-ID: <a1@x>", "List-Id: Dev list <dev.lists.example.com>", "", "Hello wizard world. The quick brown fox.")
    m("arch/cur/a1dup:2,F", alice, me, "Subject: variant subject", dt % 1, "Message-ID: <a1@x>", "", "sorcerer")
    m("INBOX/cur/a2:2,FRS", "From: Bob <bob@example.net>", "To: Alice Smith <alice@example.com>",
      "Subject: Re: Running detailed plans", dt % 2, "Message-ID: <a2@x>", "In-Reply-To: <a1@x>",
      "References: <a1@x>", "", "> quoted", "details added", "-- ", "sigword")
    m("INBOX/new/a3", 'From: "Smith, Carol" <carol@example.com>', me, "Subject: ghostchild", dt % 3,
      "Message-ID: <a3@x>", "In-Reply-To: <missing@x>", "References: <root@x> <missing@x>", "", "orphan")
    m("arch/cur/b1:2,", "From: Dan <dan@example.com>", me, "Subject: other branch", dt % 4, "Message-ID: <b1@x>",
      "References: <root@x>", "", "branch")
    m("mh/1", "From: noid@example.com", "Subject: no message id", dt % 5, "", "body noid")
    m("mh/sub/2", "From: eve@example.com", "Subject: =?utf-8?q?Caf=C3=A9_na=C3=AFve?=", "Message-ID: <nodate@x>", "", "x")
    m("mh/notmail", "just some text")
    m("mh/mbox", "From x@y Tue Dec 1 10:00:00 2026", "From: x@y", "Subject: single mbox", "Message-ID: <mb@x>", "", "mb")
    m("mh/mbox2", "From x@y Tue Dec 1 10:00:00 2026", "From: x@y", "Subject: m1", "Message-ID: <mb1@x>", "", "mb", "",
      "From x@y Tue Dec 1 10:00:00 2026", "From: x@y", "Subject: m2", "Message-ID: <mb2@x>", "", "mb")
    m("mh/x.skip", "From: x@y", "Subject: skipped", "", "x")
    m(".hidden/cur/h:2,S", "From: h@x", "Subject: hidden folder", "Message-ID: <h@x>", "", "peekaboo")
    m("INBOX/cur/mime:2,", alice, me, "Subject: attach", dt % 6, "Message-ID: <mime@x>",
      "Content-Type: multipart/mixed; boundary=B", "", "--B", "Content-Type: multipart/alternative; boundary=C", "",
      "--C", "Content-Type: text/plain", "", "plainword", "--C", "Content-Type: text/html", "",
      '<html><b class="attrword">htmlword</b></html>', "--C--", "--B",
      'Content-Type: application/pdf; name="report.pdf"', 'Content-Disposition: attachment; filename="report-final.pdf"',
      "Content-Transfer-Encoding: base64", "", "aGVsbG8=", "--B", "Content-Type: text/plain",
      'Content-Disposition: attachment; filename="notes.txt"', "", "attachedtextword", "--B",
      "Content-Type: message/rfc822", "", "From: inner@example.com", "Subject: innersubj", "Message-ID: <inner@x>", "",
      "innerbody", "--B--")
    for i, how in enumerate(("attachment; filename=fwd.eml", "inline")):
        m("fwd/%d" % i, alice, me, "Subject: forwarded", (dt % 7).replace(":00:", ":%02d:" % i), "Message-ID: <fwd%d@x>" % i,
          "Content-Type: multipart/mixed; boundary=B", "", "--B", "", "see below", "--B", "Content-Type: message/rfc822",
          "Content-Disposition: " + how, "", "From: deep@example.com", "Subject: deepsubj", "", "deeptext", "--B--")
    m("enc/2", alice, me, "Subject: signed", dt % 8, "Message-ID: <signed@x>",
      "Content-Type: multipart/signed; boundary=B; protocol=\"application/pgp-signature\"", "", "--B", "", "signedtext", "--B",
      "Content-Type: application/pgp-signature", "Content-Disposition: attachment; filename=signature.asc", "", "sig", "--B--")
    m("enc/1", b"From: =?iso-8859-1?q?J=F6rg?= <j@x>", "Subject: charset", "Message-ID: <cs@x>",
      "Content-Type: text/plain; charset=iso-8859-1", "", b"caf\xe9 \x93smart\x94")
    ids = ["<a b@x>", "<<c@x>", "<d@x>>", "e@x", "f@x (comment)", "(c1) <g@x>", '"q"@x', "<h1@x> <i@x>", "<>", "<j",
           "k l", "<m@[1.2.3.4]>", "<n@x\n y>", "", "<o(p)q@x>", '<"r s"@x>', "<<s>@t>", "<v>", "<w@x>.junk",
           'q"u)ote@x', "<" + "L" * 189 + ">", "<" + "L" * 187 + "@x>", "<" + "M" * 300 + "@x>"]
    for i, v in enumerate(ids):
        m("ids/%02d" % i, "From: z@y", "Subject: idcase %d" % i, "Message-ID: " + v, "", "idbody%d" % i)
    refs = ["<a@r1> <b@r1>", "c@r2 d@r2", "<e @r3>", '"phr" <f@r4>, <g@r4>', "<h@r5><i@r5>", "about <j@r6>; k@r6",
            "<l@r7", "(cmt <m@r8>) <n@r8>", "<p@r9> junk <q@r9", "<<s@r10>>"]
    for i, v in enumerate(refs):
        m("refs/%02d" % i, "From: z@y", "Subject: refcase", "Message-ID: <ref%d@z>" % i, "References: " + v,
          "Date: Mon, 02 Nov 2026 10:%02d:00 +0000" % i, "", "r")
        # Threads with the message above only if the reference was understood.
        for j, r in enumerate(re.findall(r"[a-z]@r\d+", v)):
            m("refs/%02d.%d" % (i, j), "From: z@y", "Subject: target", "Message-ID: <%s>" % r,
              "Date: Mon, 02 Nov 2026 11:%02d:%02d +0000" % (i, j), "", "r")
    for i, (f, s) in enumerate([
            ('"Doe, Jane" <jane.doe@x.com>', "Re: re: RE: Hi\tthere\n  fold"), ('"Doe, Jane" <jdoe@x.com>', "RE: caps"),
            ("q@x (Name)", "re: lower"), ("A <a@x>, B <b@x>", "Re:nospace"), ("undisclosed", "Re: "),
            ("=?utf-8?q?=C3=89mile?= <e@x>", 'quote " back \\ slash'), ("<bare@x>", "ctl \x07 bell")]):
        m("names/%d" % i, "From: " + f, "Subject: " + s, "Message-ID: <name%d@x>" % i, "", "n")
    for i, date in enumerate(["Tue, 13 Oct 2026 10:00:00", "Tue Oct 13 10:01:00 2026", "13 October 2026 10:02:00", "13-Oct-2026 10:03:00",
                              "2026-10-13 10:04:00", "10/13/2026 10:05", "Oct 13, 2026 10:06:00 AM", "Tue, 13 Oct 2026 10:07:00 EST",
                              "Tue, 13 Oct 26 10:08:00 +0100", "Tuesday, 13-Oct-26 10:09:00 GMT", "Tue, 13 Oct 2026 10:10:00 +0000 (UTC)"]):
        m("dates/%d" % i, "From: d@x", "Subject: dated", "Message-ID: <date%d@x>" % i, "Date: " + date, "", "n")
    m("asia/1", "From: a@x", "Subject: =?gb2312?B?1tDOxNfW?=", "Message-ID: <gb@x>", "Content-Type: text/plain; charset=gb2312", "",
      b"\xd6\xd0\xce\xc4")
    m("asia/2", "From: a@x", b"Subject: raw caf\xe9 header", "Message-ID: <raw@x>", "", "n")
    m("asia/3", "From: a@x", "Subject: url", "Message-ID: <url@x>", "", "https://ex.com/" + "q" * 70 + "/view")
    m("names/nofrom", "From:", "Subject:", "Message-ID: <nofrom@x>", "", "n")
    m("names/onlyto", "To: x@y", "", "n")

    # Forms of a message for `show` and `reply`.
    from_, ct = "From: Shown <s@x>", "Content-Type: "
    m("show/1", from_, "To: b@x", "Cc: c@x, D <d@x>", "Bcc: e@x", "Reply-To: r@x", "Subject: hdrs", "List-Id: <l.x>",
      "Date: Thu, 1 Jan 2026 10:00:00 -0500", "Message-ID: <s1@x>", "", "From here", ">From there")
    m("show/2", from_, "Subject: qp", "Message-ID: <s2@x>", ct + "text/plain; charset=iso-8859-1",
      "Content-Transfer-Encoding: quoted-printable", "Content-ID: <cid@x>", "", "caf=E9 =", "soft")
    m("show/3", from_, "Subject: html", "Message-ID: <s3@x>", ct + "text/html; charset=utf-8", "", "<p>h\u00e9</p>")
    m("show/4", from_, "Subject: bin", "Message-ID: <s4@x>", ct + 'IMAGE/PNG; name="p q.png"',
      "Content-Disposition: INLINE", "Content-Transfer-Encoding: Base64", "", "aGVs", "bG8=")
    m("show/5", from_, "Subject: signed", "Message-ID: <s5@x>", ct + "multipart/signed; boundary=B", "", "preamble", "--B",
      ct + "text/plain", "", "sig text", "--B", ct + "application/pgp-signature", "", "sig", "--B--", "epilogue")
    m("show/6", from_, "Subject: noboundary", "Message-ID: <s6@x>", ct + "multipart/mixed", "", "plain stuff")
    m("show/7", from_, "Subject: no parts", "Message-ID: <s7@x>", ct + "multipart/mixed; boundary=Z", "", "--Z--")
    m("show/8", b"From: a@x\r\nDate: Sat, 3 Jan 2026 10:00:00 +0000\r\nSubject: crlf\r\nMessage-ID: <s8@x>\r\n\r\nline1\r\nline2\r")
    m("show/9", from_, "Subject: nested", "Date: Fri, 2 Jan 2026 10:00:00 +0000", "Message-ID: <s9@x>", ct + "multipart/mixed; boundary=A", "", "--A", "",
      "no header", "--A", ct + "message/rfc822", 'Content-Disposition: attachment', "",
      "From: in@x", "To: t@x", "Subject: inner", "Date: Tue, 1 Dec 2026 10:00:00 +0000", ct + "multipart/mixed; boundary=C", "",
      "--C", ct + "text/plain", "", "one", "--C", ct + "text/html", "", "<b>two</b>", "--C--", "--A--")
    m("show/10", 'From: "Doe, Jane" <j@x>', 'To: "a.b c" <a@x>, Team: g1@x, G <g2@x>;, undisclosed-recipients:;', "Cc: =?utf-8?q?J=C3=B6rg?= <j@y>,",
      " a@x", "Subject: =?utf-8?q?C=C3=A9?= x", "Message-ID: <s10@x>", "", "\ttab \x01 \"q\" \\ end")
    refs = " ".join("<reference-number-%d@example.org>" % i for i in range(9))
    for n, lines in enumerate([
        ["From: Ann <ann@x>", "To: Me <ME@example.org>, Bob <bob@x>", 'Cc: "C, D" <cd@x>', "References: " + refs],
        ["From: Me <me@example.org>", "To: Bob <bob@x>", "Cc: ann@x"], ["From: L <l@x>", "To: list@x", "Reply-To: list@x"],
        ["From: L <l@x>", "To: dev@list", "Delivered-To: alias@example.org"],
        ["From: L <l@x>", "To: dev@list", "Received: from a by b for <alias@example.org>; x"],
        ["From: L <l@x>", "To: " + ", ".join("Person Number %d <person%d@example.net>" % (i, i) for i in range(9))],
        ["From: L <l@x>", "To: me@example.org", "In-Reply-To: <only@x>"], ["From: a@x, b@x", "To: Team: g1@x, me@example.org;"]], 1):
        m("reply/%d" % n, *lines, "Subject: RE: answer" if n == 2 else "Subject: answer", "Message-ID: <e%d@x>" % n, "", "text", "", "> quoted", "-- ", "sig")
    m("show/11", "Subject: nobody", "Message-ID: <s11@x>", "", "")
    for n, refs, irt in (("p", "", ""), ("q", "<p@t> <lost@t>", ""), ("r", "<p@t> <lost@t>", "<lost@t>"), ("s", "<q@t>", "<p@t>"),
                         ("t", "<p@t> <q@t>", "foo <r@t> bar"), ("u", "<gone@t>", ""), ("v", "<gone@t> <u@t>", "")):
        m("tree/" + n, "From: %s@t" % n, "Subject: tree", "Message-ID: <%s@t>" % n, *(["References: " + refs] if refs else []),
          *(["In-Reply-To: " + irt] if irt else []), "", "in " + n)


QUERIES = [
    "*", "tag:inbox", "tag:inbox and tag:unread", "tag:inbox tag:flagged", "not tag:inbox", "tag:none", "wizard", "sorcerer",
    "Wizard", "wizards", "fox", '"quick brown"', '"brown quick"', "quick-brown", "wiz*", "from:alice", "from:smith",
    "from:alice@example.com", "to:me@example.org", "to:bob", "subject:detailed", 'subject:"running detailed"', "running",
    "Running", "details", "detail", "sigword", "quoted", "plainword", "htmlword", "attrword", "attachedtextword",
    "innerbody", "innersubj", "attachment:report", "attachment:report-final.pdf", "mimetype:application/pdf", "mimetype:pdf",
    "mimetype:message/rfc822", "body:alice", "body:wizard", "List:dev", "List:dev.lists.example.com", "cafe", "café", "naïve",
    "smart", "jörg", "peekaboo", "path:INBOX/cur", "path:INBOX/**", "path:mh", "path:mh/", "path:mh/**", "path:**", 'path:""',
    "folder:INBOX", "folder:inbox", "folder:mh", "folder:mh/sub", "folder:.hidden", "id:a1@x", "id:a1@x id:a2@x", "id:nope",
    "mid:a1@x", 'id:"q""u)ote@x"', "is:flagged", "tag:Inbox", "thread:1", "tag:flagged or wizard", "tag:flagged xor wizard",
    "wizard and not tag:flagged", "wizard not tag:flagged", "(tag:flagged or orphan) and from:carol", "(tag:flagged", "tag:flagged)",
    "tag:a or", "*  and tag:inbox", "foo:bar", "a1@x", "example.com", "", "AND", "tag:inbox AND NOT from:alice",
    "from:alice from:bob", "from:alice or from:bob and subject:attach", "property:a=b", "subject:café", "-tag:inbox",
    "subject:run", "from:smiths", 'subject:"(plans detailed)"', "tag:deleted", "idbody3", "don't", "deeptext", "deepsubj",
    "tag:inbox not tag:flagged tag:replied", "tag:inbox and not tag:flagged tag:replied",
    "not tag:flagged wizard", "wizard not fox tag:flagged", "is:flagged tag:inbox", "id:a1@x mid:a2@x", "tag:inbox -tag:flagged wizard",
    "wizard-*", "wiz-*", "https://ex.com/" + "z" * 70 + "/view", "ex.com view", "subject:dated", "subject:café header", "中文", "attachment:fwd.eml", "attachment:signature.asc", "tag:attachment", "tag:signed", "signedtext",
]

# Terms that need more than one index lookup, and queries in queries.
QUERIES += [
    "tag:/^in/", "tag:/IN/", "tag:/^(inbox|flagged)$/", 'tag:"/^(inbox|flagged)$/"', "tag:/x", "tag:/[/", "is:/flag/", "mid:/^a[12]@/",
    "id:/a1/", "from:/Smith/", "from:/smith/", 'from:"/Alice S/"', "subject:/etail/", "subject:/^Re:/", 'subject:"/^$/"', "path:/INB/",
    "path:/^mh$/", "folder:/^INBOX$/", "folder:/cur/", "property:/a/", "not tag:/e/", "tag:inbox and not tag:/^fla/",
    "date:2026-12-01..", "date:..2026-12-05", "date:2026-12-01..2026-12-05", "date:2026-12-03", "date:2026-12", "date:@0..@5",
    "date:1970", "date:..", "date:2026-12-05..2026-12-01", "date:garbage", "date:2026..!", "date:dec", "not date:2026", "0..5",
    "1796083200..", "..1796083200", "date:2026-12-02_10:00..2026-12-04_12:00", "date:2020-01-01..5y",
    "lastmod:0..", "query:mine", "query:nested", "query:mine and tag:flagged", "not query:mine",
    "thread:{from:bob}", 'thread:"{from:bob or from:carol}"', "thread:{tag:none}", 'thread:"{from:bob}" and from:alice', "not thread:{from:bob}",
    "running NEAR wizard", "quick NEAR/1 fox", "quick NEAR/2 fox", "fox NEAR/2 quick", "fox ADJ/2 quick", "quick ADJ/2 fox", "quick ADJ/1 fox",
    "quick ADJ fox", "quick near fox", "quick NEAR/1 brown NEAR/1 fox", "fox ADJ/1 brown ADJ/1 quick", "quick ADJ/1 brown ADJ/1 fox", "fox near",
    'subject:"(plans or attach)"', 'subject:"(plans and not detailed)"', 'from:"(alice or bob)"', 'subject:"(running detailed)"',
]
SEXP = [
    "()", "(and)", "(or)", "(not)", "*", "wizard", "Wizard", '"wizards"', "wizards", '"quick brown"', "quick-brown", "(starts-with wiz)", "(tag inbox)", "(tag inbox flagged)",
    "(tag (or inbox flagged))", "(tag (not inbox))", "(tag *)", "(not (tag *))", "(tag (starts-with in))", "(tag (rx ^in))", "(tag (regex e))", "(is unread)",
    "(and (tag inbox) (from bob))", "(or (tag flagged) (from bob))", "(not (tag inbox) (tag flagged))", "(from alice)", "(from Alice)", '(from "Alice Smith")',
    "(from (rx Smith))", "(from *)", "(subject *)", "(not (subject *))", "(to *)", "(not (to *))", "(attachment *)", "(attachment report)", "(attachment (starts-with rep))",
    "(mimetype text)", "(mimetype application/pdf text/html)", "(mimetype *)", "(body wizard)", "(body *)", "(subject running)", '(subject "running")', "(subject (starts-with run))",
    '(subject (rx "^Re:"))', "(id a1@x a2@x)", "(id (starts-with a))", "(mid (rx ^a1@))", "(id)", "(tag)", "(path INBOX/cur)", '(path "INBOX/**")', "(path (rx mh))", '(path "")',
    "(folder INBOX mh)", '(folder "")', "(folder (rx INB))", "(folder (starts-with INB))", "(property a=b)", "(thread (of (from bob)))", "(thread (matching (from bob) (to me)))",
    "(tag (of (id a1@x)))", "(folder (of (id a1@x)))", "(subject (of (id b1@x)))", "(from (matching (id a1@x)))", "(to (matching (id a1@x)))", "(attachment (of (id mime@x)))",
    "(mimetype (of (id mime@x)))", "(id (of (id a1@x)))", "(date 2026)", "(date 2026-12-01 2026-12-05)", '(date 2026-12-01 "")', "(date * 2026-12-05)", "(date 1 2 3)", "(date x)",
    "(lastmod 0 *)", '(infix "tag:inbox and from:bob")', "(query mine)", "(query nested)", "(plain)", "(both inbox running)", "(both inbox)",
    "(List dev)", "(List *)", "(not (List *))", "(List (starts-with de))", "(bogus x)", "(", ")", "(tag", '(tag "in', "((tag inbox))", "(body (rx x))", "(and (tag inbox) (infix \"wizard\"))",
    '(tag "in\\"box")', "(date)", "(and wizard (not (from bob)))", "(to me@example.org)", "(thread *)", "(subject (and running detailed))", "(infix \"tag:\")",
]


class Side:
    def __init__(self, name, binary, base, source, sync):
        self.name, self.binary = name, binary
        self.home = os.path.join(base, name)
        self.root = os.path.join(self.home, "mail")
        self.step, self.seen = 0, {}
        os.makedirs(self.home)
        if source:
            shutil.copytree(source, self.root, copy_function=os.link, ignore=shutil.ignore_patterns(".notmuch"))
        else:
            build(self.root)
        with open(os.path.join(self.home, ".notmuch-config"), "w") as f:
            f.write(CONFIG.format(root=self.root, sync=sync))
        keep = {k: v for k, v in os.environ.items() if k in ("PATH", "LD_LIBRARY_PATH")}
        self.env = dict(keep, HOME=self.home, TZ="UTC", LC_ALL="C.UTF-8")

    def settle(self):
        """Gives folders old times, new ones only where something changed. How
        a folder changed just now is treated depends on the clock."""
        self.step += 1
        for path, dirs, files in os.walk(self.root):
            if ".notmuch" in dirs:
                dirs.remove(".notmuch")
            here = (sorted(dirs), sorted(files))
            if self.seen.get(path, (None,))[0] != here:
                self.seen[path] = (here, 1_700_000_000 + 10 * self.step)
            os.utime(path, (self.seen[path][1],) * 2)

    def run(self, args, stdin=b""):
        if args[0] == "new":
            os.makedirs(os.path.join(self.root, ".notmuch"), exist_ok=True)
            self.settle()
        p = subprocess.run([self.binary, *args], input=stdin, capture_output=True, env=self.env, cwd=self.home, timeout=3000)
        return p.returncode, p.stdout, p.stderr

    def normal(self, out):
        if self.name == "ours":
            # Exact, known differences that would otherwise appear everywhere.
            # DAT-7: long IDs are kept instead of being replaced by a hash.
            long = b"M" * 300 + b"@x"
            out = out.replace(long, b"notmuch-sha1-" + hashlib.sha1(long + b"\0").hexdigest().encode())
            # Settings with defaults that 0.38 does not list.
            out = re.sub(rb"^(index\.decrypt=auto|search\.authors(_matched)?_separator=.*)\n", b"", out, flags=re.M)
        out = out.replace(self.root.encode(), b"ROOT").replace(self.home.encode(), b"HOME")
        out = re.sub(rb"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\t\d+", b"UUID\tREV", out)
        seen = {}
        return re.sub(rb'(thread:|"thread": "|:thread "|^\["|^")([0-9a-f]{16})(?=\b)',
                      lambda m: m[1] + b"T%d" % seen.setdefault(m[2], len(seen)), out, flags=re.M)


def undated(text):
    """Dates change their form as they age, so pinned output has a mark instead."""
    months = "January|February|March|April|May|June|July|August|September|October|November|December"
    return re.sub(r"\b(?:(?:%s) \d\d|\d{4}-\d\d-\d\d)(?![\w-]| \d{4})" % months, "DATE", text)


def build_program():
    """An old binary would pass without testing anything. docker.sh builds it
    outside the container and sets NMDIFF_NO_BUILD."""
    if os.environ.get("NMDIFF_NO_BUILD"):
        return
    root = os.path.join(HERE, "../..")
    subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=root, check=True)


class Diff:
    def __init__(self, ref, ours, verbose):
        self.ref, self.ours, self.verbose = ref, ours, verbose
        with open(os.path.join(HERE, "allowed.json")) as f:
            self.allowed = json.load(f)
        self.same = self.expected = 0
        self.used, self.bad, self.found = set(), [], {}

    def check(self, args, stdin=b"", unordered=False, only_ref_ok=False):
        r, o = self.ref.run(args, stdin), self.ours.run(args, stdin)
        a, b = self.ref.normal(r[1]), self.ours.normal(o[1])
        if unordered:
            # Threads are numbered by first appearance, which depends on order.
            a, b = (re.sub(rb'(thread:|"thread": "|^)T\d+', rb"\1T", x, flags=re.M) for x in (a, b))
            a, b = (b"\n".join(sorted(l.strip(b"[],") for l in x.splitlines())) for x in (a, b))
        if (r[0], a) == (o[0], b):
            self.same += 1
            return True
        if r[:2] == (0, b"") and o[0] == 1 and b" has no part " in o[2]:
            # notmuch says nothing about a part that does not exist (SHW-8).
            self.expected += 1
            return False
        name = " ".join(args)
        ours = undated(b.decode("utf-8", "backslashreplace")).splitlines()
        rule = self.allowed.get(name)
        if rule and (rule["exit"], rule["ours"]) == (o[0], ours):
            self.expected += 1
            self.used.add(name)
            if self.verbose:
                print("allowed (%s): %s" % (rule["why"], name))
            return False
        self.found[name] = {"exit": o[0], "ours": ours}
        self.bad.append(name)
        print("DIFFERENT: %s   exit %d / %d   %s" % (name, r[0], o[0], o[2].decode("utf-8", "replace").strip()[:200]))
        la, lb = a.splitlines(), b.splitlines()
        sa, sb = set(la), set(lb)
        for tag, lines in (("  notmuch ", [x for x in la if x not in sb]), ("  ours    ", [x for x in lb if x not in sa])):
            for x in lines[:4]:
                print(tag, re.sub(r"(.)\1{20,}", lambda m: "%s*%d" % (m[1], len(m[0])), x.decode("utf-8", "backslashreplace"))[:200])
            if len(lines) > 4:
                print(tag, "... %d more" % (len(lines) - 4))
        if sa == sb:
            moved = next(((x, y) for x, y in zip(la, lb) if x != y), None)
            print("  same lines, different order, first:", moved)
        return False


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--mail")
    p.add_argument("--words", nargs="*", default=[])
    p.add_argument("--only", nargs="*", help="show, people or search; they can run at the same time")
    p.add_argument("-v", action="store_true")
    p.add_argument("--found", metavar="FILE", help="write new differences here, in the form of allowed.json")
    a = p.parse_args()
    ref = os.environ.get("NOTMUCH_REF") or sys.exit("Set NOTMUCH_REF to a notmuch binary.")
    build_program()
    base = tempfile.mkdtemp(prefix="nmdiff", dir=os.environ.get("NMDIFF_TMP"))
    try:
        # With shared (hard-linked) mail, renaming files is still safe.
        sync = "true"
        d = Diff(Side("ref", ref, base, a.mail, sync), Side("ours", OURS, base, a.mail, sync), a.v)
        d.check(["new"])
        d.check(["new", "--quiet"])
        dump = lambda: d.check(["dump"], unordered=True)
        dump()
        for out in ("messages", "threads", "files"):
            d.check(["count", "--output=" + out, "*"])
        if a.mail:
            for q in a.words:
                for out in ("messages", "threads", "files"):
                    d.check(["count", "--output=" + out, "--", q])
                d.check(["search", "--output=messages", "--", q], unordered=True)
                d.check(["search", "--format=json", "--", q], unordered=True)
        else:
            parts = {"show": show, "people": people, "search": synthetic}
            for name in a.only or parts:
                parts[name](d)
        migrate(d)
    finally:
        shutil.rmtree(base, ignore_errors=True)
    print("%d same, %d allowed, %d different" % (d.same, d.expected, len(d.bad)))
    unused = d.allowed.keys() - d.used if not a.mail and not a.only else []
    if unused:
        for name in unused:
            print("UNUSED rule: %s (%s)" % (name, d.allowed[name]["why"]))
    if a.found:
        with open(a.found, "w") as f:
            json.dump(d.found, f, indent=1, ensure_ascii=False)
    sys.exit(bool(d.bad or unused))


def synthetic(d):
    for q in QUERIES:
        d.check(["count", "--", q])
        d.check(["search", "--output=messages", "--format=json", "--", q])
        d.check(["search", "--", q])
    for q in SEXP:
        d.check(["count", "--query=sexp", "--", q])
        d.check(["search", "--query=sexp", "--output=messages", "--format=json", "--", q])
    d.check(["search", "sexp:(tag inbox)"])
    d.check(["search", 'sexp:"(and (tag inbox) (from bob))" or tag:flagged'])
    for o in ("--exclude=false", "--exclude=all", "--exclude=flag", "--sort=oldest-first", "--format=json"):
        for q in ("*", "tag:inbox", "from:bob", "id:a1@x"):
            d.check(["search", o, "--", q])
    for args in (["--output=tags", "*"], ["--output=files", "id:a1@x"], ["--output=files", "--duplicate=2", "*"],
                 ["--output=messages", "*"], ["--output=messages", "--format=text0", "*"], ["--output=messages", "--duplicate=2", "*"], ["--output=messages", "--format=json", "id:a1@x id:a2@x"],
                 ["--output=messages", "--format=text0", "id:a1@x"], ["--output=messages", "--format=json", "id:none"],
                 ["--format=json", "id:none"], ["--format=sexp", "id:none"], ["--format=sexp", "id:a1@x"], ["--format=text0", "*"],
                 ["--output=tags", "--format=json", "*"], ["--output=tags", "--format=sexp", "*"],
                 ["--output=threads", "--format=json", "id:a1@x"], ["--limit=1", "path:INBOX/**"], ["--offset=1", "--limit=1", "path:INBOX/**"],
                 ["--offset=-1", "path:INBOX/**"], ["--limit=0", "*"], [], ["--bogus", "*"], ["--output=bogus", "*"],
                 ["--format=json", "--format-version=6", "*"], ["--format=json", "--format-version=1", "id:a1@x"]):
        # A message's files come in no particular order.
        d.check(["search", *args], unordered="--output=files" in args)
    d.check(["count", "--lastmod", "*"])
    d.check(["count", "--batch"], b"tag:inbox\n\nfrom:bob\n")
    d.check(["count", "--batch", "x"])
    d.check(["bogus"])
    for key in ("new.tags", "new.ignore", "search.exclude_tags", "user.name", "nosuch.key", "built_with.sexp_queries",
                "database.autocommit", "database.mail_root", "database.hook_dir"):
        d.check(["config", "get", key])
    for args in (["foo.bar", "a b"], ["foo.list", "x", "y"], ["foo.semi", "x;y"], ["--database", "query.t", "tag:x"], ["foo.bar"]):
        d.check(["config", "set", *args])
        d.check(["config", "list"])
    state = lambda: (d.check(["dump"], unordered=True), d.check(["search", "--output=files", "*"], unordered=True))
    for args in (["+new1", "tag:inbox"], ["+x", "-inbox", "from:bob"], ["+a", "+b", "-a", "id:a3@x"], ["-unread", "id:a3@x"],
                 ["+flagged", "--", "id:b1@x"], ["+with space", "id:a1@x"], ["+a"], ["*"], ["+", "*"], ["+-a", "*"], ["+z", "id:none"],
                 ["--remove-all", "+only", "id:mb@x"], ["-replied", "-flagged", "id:a2@x"], ["+deleted", "id:mime@x"],
                 ["+on-deleted", "from:alice"], ["+draft", "+passed", "id:b1@x"]):
        d.check(["tag", *args])
        state()
    d.check(["count", "*"])
    d.check(["search", "*"])
    d.check(["tag", "--batch"], b"+b1 -- id:a1@x\nbad line\n# c\n\n+b%20 id:a1@x\n-b1 +c -- from:alice\n")
    state()
    d.check(["restore"], b"#notmuch-dump batch-tag:3 config,properties,tags\n#@ query.q2 abc\n#= a2@x k=v%20w k=2\n"
            b"+n%20w -- id:a2@x\n+x -- id:unknown@x\n+y -- tag:x\ngarbage\n+flagged +inbox -- id:a3@x\n")
    state()
    d.check(["restore", "--accumulate"], b"+acc -- id:a1@x\n")
    d.check(["restore", "--format=sup"], b"b1@x (one two)\n")
    state()
    for inc in ("config", "properties", "tags"):
        d.check(["dump", "--include=" + inc], unordered=True)
    d.check(["dump", "--format=sup"], unordered=True)
    d.check(["dump", "id:a1@x"])
    d.check(["count", "property:k=2"])

    def both(f):
        f(d.ref.root)
        f(d.ours.root)

    def step(f, *more):
        both(f)
        d.check(["new"])
        state()
        for m in more:
            d.check(m)

    r = os.path.join
    find = lambda root, start: next(r(p, n) for p, _, ns in os.walk(root) for n in ns if n.startswith(start) and ".notmuch" not in p)
    step(lambda x: os.unlink(find(x, "a1dup")), ["count", "sorcerer"], ["count", "wizard"])
    step(lambda x: os.rename(find(x, "b1:"), r(x, "INBOX/cur/b1:2,S")))
    step(lambda x: os.rename(r(x, "arch"), r(x, "archive")))
    step(lambda x: os.unlink(find(x, "a1:")), ["search", "id:a2@x"])
    step(lambda x: shutil.rmtree(r(x, "ids")))
    step(lambda x: os.rename(find(x, "a2:"), r(x, "INBOX/cur/a2")))


SHOW_IDS = ["id:s%d@x" % i for i in range(1, 12)] + ["id:mime@x", "id:p@t", "id:v@t"]


REPLIES = ["id:s1@x", "id:s2@x", "id:s3@x", "id:s5@x", "id:s9@x", "id:s10@x", "id:s11@x", "id:mime@x", "id:t@t", "id:q@t"] + ["id:e%d@x" % i for i in range(1, 9)]


def show(d):
    for q in SHOW_IDS:
        for o in (["--format=text"], ["--format=json"], ["--format=sexp"], ["--format=raw"], ["--format=mbox"], ["--format=json", "--include-html"],
                  ["--format=text", "--body=false"], ["--part=0", "--format=json"], ["--part=1"], ["--part=2"], ["--part=3"], ["--part=4"],
                  ["--part=1", "--format=json"], ["--part=3", "--format=json"], ["--part=3", "--format=text"], ["--format=json", "--format-version=2"]):
            d.check(["show", *o, "--", q])
    for args in (["--entire-thread=false", "--format=json", "id:q@t or id:t@t"], ["--entire-thread=true", "id:t@t"], ["subject:tree"], ["--format=json", "subject:tree"],
                 ["--format=json", "--sort=oldest-first", "subject:tree"], ["--format=json", "--limit=1", "subject:tree"], ["--format=json", "--offset=1", "subject:tree"],
                 ["--format=json", "--duplicate=1", "id:s1@x"], ["--duplicate=1", "id:s1@x"], ["--duplicate=9", "id:s1@x"], ["--format=raw", "subject:tree"],
                 ["--part=1", "id:none"], ["--format=json", "id:none"], ["--format=text", "id:none"], ["--format=mbox", "--part=1", "id:s1@x"],
                 ["--format=bogus", "id:s1@x"], ["--format-version=9", "id:s1@x"], []):
        d.check(["show", *args])


def people(d):
    for o in ([], ["--output=recipients"], ["--output=sender", "--output=recipients"], ["--deduplicate=address", "--output=recipients"], ["--deduplicate=no"],
              ["--output=address"], ["--format=json"], ["--format=sexp"], ["--format=text0"], ["--sort=oldest-first"], ["--output=count"],
              ["--output=count", "--format=json"], ["--output=count", "--deduplicate=no"], ["--output=bogus"]):
        for q in ("from:shown or from:doe or from:bob", "id:none"):
            d.check(["address", *o, "--", q], unordered="count" in str(o) or "--deduplicate=address" in o)
    d.check(["address"])
    for q in REPLIES:
        for o in ([], ["--reply-to=sender"], ["--format=headers-only"], ["--format=json"], ["--format=sexp"]):
            d.check(["reply", *o, "--", q])
    for args in ([], ["id:none"], ["--format=json", "id:none"], ["subject:tree"], ["--format=json", "subject:tree"], ["--format=bogus", "id:s1@x"]):
        d.check(["reply", *args])


def migrate(d):
    """notmuch's dump restores here and comes back the same, and the reverse."""
    d.ref.run(["tag", "+m1", "+odd %tag", "--", "from:e* or subject:re*"])
    _, theirs, _ = d.ref.run(["dump"])
    for source, target, name in ((d.ref, d.ours, "notmuch -> ours"), (d.ours, d.ref, "ours -> notmuch")):
        _, text, _ = source.run(["dump"])
        code, _, err = target.run(["restore"], text)
        _, back, _ = target.run(["dump"])
        # notmuch writes messages in the order they were added, we sort them.
        if sorted(back.splitlines()) == sorted(text.splitlines()) and code == 0:
            d.same += 1
        else:
            a, b = set(text.splitlines()), set(back.splitlines())
            d.bad.append(name)
            print("DIFFERENT: migration %s: %d lost, %d extra %s %s %s" % (name, len(a - b), len(b - a), list(a - b)[:4], list(b - a)[:4], err[:200]))


if __name__ == "__main__":
    main()

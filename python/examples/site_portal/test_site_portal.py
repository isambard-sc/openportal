# SPDX-FileCopyrightText: © 2026 Christopher Woods <Christopher.Woods@bristol.ac.uk>
# SPDX-License-Identifier: MIT
"""
Exercise every handler without a bridge, an agent or a network.

Run it with `python test_portal.py`, or under pytest.

This is here for two reasons. It proves the example actually works rather than
merely looking as though it should - and it shows that **the contract is testable
in isolation**. A `Job` deserialises from JSON, and `site_portal.answer()` returns the
answered job, so every instruction can be driven from a fixture. Anyone writing
a real portal should do this: it is much faster than round-tripping through two
agent networks, and it catches the cases that are awkward to provoke live, like
an award stuck pending or an instruction you do not implement.
"""

from __future__ import annotations

import datetime
import json
import logging
import tempfile
from pathlib import Path

import openportal

import site_portal
import store

# The cast. `allocator` is the awarding portal, `site` is us, and `cluster1` and
# `cluster2` are two resources we offer - virtual agents on this portal that
# `allocator` addresses directly.
#
# Two awards, on two resources, each mapped to a project of ours:
#
#     allocator.site.cluster1   myaward1.allocator  ->  myproject1.site
#     allocator.site.cluster2   myaward2.allocator  ->  myproject2.site
#
# Most checks below use the first pair. `cluster2` is here because with one
# resource the most important property of an offering is invisible: an award
# lives on one resource, and the other knows nothing about it.

#: What the awarding portal calls the award we mostly work with.
AWARD = "myaward1.allocator"

#: The project we attach it to. The two halves of the mapping.
LOCAL_PROJECT = "myproject1.site"

#: A second award, on the other resource.
AWARD2 = "myaward2.allocator"
LOCAL_PROJECT2 = "myproject2.site"

OFFERING = "cluster1"
OTHER_OFFERING = "cluster2"

#: The award's members. The same two the README and `example.py` use, so all
#: three describe one award rather than three similar ones.
LEAD = "alice@example.com"
MEMBER = "bob@example.com"

#: What each resource's operators agreed with `allocator`: one of our node hours
#: is four of their GPU hours on `cluster1`, two on `cluster2`. Nothing derives
#: these - they are agreements.
AGREED = {"GPUHR": 4}
AGREED_OTHER = {"GPUHR": 2}


def make_job(
    instruction: str,
    *,
    offering: str = OFFERING,
    forwarded_for: str | None = None,
) -> openportal.Job:
    """
    A pending bridge-board job, as `fetch_job` would return it.

    The destination ends with the offering - `site.bridge.cluster1` - which
    is how the portal knows which resource the request is about. `forwarded_for`
    carries the awarding portal's original `allocator.site.cluster1` when there is
    one, and takes precedence.

    Note `state` is capitalised on the wire (`"Pending"`, not `"pending"`) -
    Python lower-cases it only for display.
    """
    return openportal.Job.from_json(
        json.dumps(
            {
                "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
                "created": 1700000000,
                "changed": 1700000000,
                "expires": 4000000000,
                "version": 1,
                "command": f"site_portal.bridge.{offering} {instruction}",
                "state": "Pending",
                "result": None,
                "result_type": None,
                "forwarded_for": forwarded_for,
            }
        )
    )


def details(
    template: str = "standard",
    members: dict[str, str] | None = None,
    allocation: str = "1000 NHR",
    **extra,
) -> str:
    """
    An `AwardDetails` JSON blob, as an awarding portal would send it.

    `members` maps email to role. Roles are free-form strings agreed between the
    two portals - "Project Lead", "Project Member" and so on - and the awarding
    portal always sends the **whole** set, so passing a different one here is how
    a membership change arrives.

    `allocation` defaults to this site's own unit, so that the figures checked
    elsewhere in this suite are not multiplied by a conversion factor. An award
    *must* carry one - an award of nothing is not an award - which the unit
    section below checks.
    """
    d = openportal.AwardDetails()
    d.name = extra.pop("name", "My First Award")
    d.project_template = openportal.ProjectTemplate(template)

    d.allocation = openportal.Allocation.from_string(allocation)

    for email, role in (members or {LEAD: "Project Lead"}).items():
        d.add_member(email, role)

    for key, value in extra.items():
        setattr(d, key, value)
    return d.to_json()


def portal_answer_mapping(award: str, offering: str = None):
    """The `ProjectMapping` this site currently answers for one award."""
    job = make_job(
        f"get_project_mapping {award}",
        offering=offering or OFFERING,
    )
    return site_portal.answer(job).result


def approve(award: store.Award, local: str, on: datetime.date = None) -> store.Award:
    """Attach an award to one of our projects, as the operator API does."""
    return store.attach(award, local, on or datetime.date.today())


def set_usage(local: str, usage: dict) -> None:
    """Record usage against one of *our* projects, as the operator API does."""
    project = store.load_project(local)
    project.raw["usage"] = usage
    store.save_project(project)


def set_final(local: str, months: list) -> None:
    """Declare months final on one of our projects."""
    project = store.load_project(local)
    project.raw["final_months"] = months
    store.save_project(project)


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"{name} FAILED {detail}")
    print(f"  {name:52} OK {detail}")


def run() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        store.STATE_DIR = Path(tmp)
        _run_all()


def _run_all() -> None:
    print("\n-- what this site offers ---------------------------------------")

    # Offerings are state, not a constant, so a fresh portal offers nothing and
    # the suite starts by adding the two resources it works with. This is the
    # same call `POST /offerings` makes.
    check("a fresh portal offers nothing", site_portal.offering_names() == [])

    site_portal.add_offering(OFFERING, ["standard", "large"], conversions=AGREED)
    site_portal.add_offering(OTHER_OFFERING, ["standard"], conversions=AGREED_OTHER)
    check(
        "both resources are now offered",
        site_portal.offering_names() == [OFFERING, OTHER_OFFERING],
        f"-> {site_portal.offering_names()}",
    )
    check(
        "each carries its own templates",
        site_portal.templates_for(OFFERING) == {"standard", "large"}
        and site_portal.templates_for(OTHER_OFFERING) == {"standard"},
    )

    # Adding one twice is an update, not an error - the operator API is retried
    # like everything else here.
    site_portal.add_offering(OTHER_OFFERING, ["standard", "small"])
    check(
        "re-adding a resource updates its templates",
        site_portal.templates_for(OTHER_OFFERING) == {"standard", "small"},
    )
    site_portal.add_offering(OTHER_OFFERING, ["standard"])
    check("still two resources", len(site_portal.offerings()) == 2)

    for bad in ["", "-lead", "my.cluster", "my cluster", "caf\u00e9"]:
        try:
            site_portal.add_offering(bad, ["standard"])
            raise AssertionError(f"{bad!r} should not be a usable offering name")
        except ValueError:
            pass
    check("a name that could not be part of a destination is refused", True)

    # There is no default template. A resource that accepts none would reject
    # every award made through it, and guessing one on the site's behalf would
    # publish a policy nobody decided.
    for no_templates in [[], [""], ["  "], None]:
        try:
            site_portal.add_offering("cluster9", no_templates)
            raise AssertionError(f"{no_templates!r} should not be accepted")
        except ValueError:
            pass
    check("a resource with no templates is refused", "cluster9" not in site_portal.offering_names())

    print("\n-- create_award, and the pending answer -------------------------")

    # A new award is recorded and answers "not yet", because a human has not
    # looked at it. This is the normal first response, not a fault.
    # Dates the whole suite works in. The first of the current month is used
    # both as the day the award is attached and as the day usage lands on, so
    # every figure is inside `this_month` whenever the suite is run - and inside
    # the award's attachment window, which is what decides whether the award is
    # billed for it at all (§4.1.2).
    today = datetime.date.today()
    month_start = today.replace(day=1)
    a_day_this_month = month_start.isoformat()
    this_month_key = f"{today.year:04d}-{today.month:02d}"

    job = site_portal.answer(make_job(f"create_project {AWARD} {details()}"))
    check("new award is answered with an error", job.is_error)
    check(
        "...and the error is ManagedProjectPendingError",
        type(job.error) is openportal.ManagedProjectPendingError,
        f"-> {job.error}",
    )
    check("...carrying the award_pending kind", job.error_kind == "award_pending")
    check(
        "the award was recorded on that offering",
        store.load(OFFERING, AWARD) is not None,
    )

    print("\n-- idempotency: the same create arrives again -------------------")

    # The awarding portal re-sends this every cycle. It must not create a
    # second award, and must answer the same way.
    again = site_portal.answer(make_job(f"create_project {AWARD} {details()}"))
    check(
        "a repeated create answers the same",
        type(again.error) is openportal.ManagedProjectPendingError,
    )
    check("still exactly one award", len(store.all_awards()) == 1)

    print("\n-- a rejected template -----------------------------------------")

    bad = site_portal.answer(make_job(f"create_project myaward5.allocator {details('gpu-mega')}"))
    check(
        "an unoffered template is rejected terminally",
        type(bad.error) is openportal.ManagedProjectRejectedError,
        f"-> {bad.error}",
    )
    check("...carrying the award_rejected kind", bad.error_kind == "award_rejected")

    print("\n-- approval names the project on our side ----------------------")

    # Approving is what attaches the award to a project of ours - newly created
    # or pre-existing. That project's identifier is our half of the mapping.
    award = store.load(OFFERING, AWARD)
    approve(award, LOCAL_PROJECT, month_start)
    store.save(award)

    job = site_portal.answer(make_job(f"create_project {AWARD} {details()}"))
    check("an approved award answers with a mapping", not job.is_error)
    check(
        "...pairing their award id with our project id",
        str(job.result) == f"{AWARD}:{LOCAL_PROJECT}",
        f"-> {job.result}",
    )
    check("...typed as a ProjectMapping", type(job.result) is openportal.ProjectMapping)
    check(
        "...their half is the award they asked about",
        str(job.result.project) == AWARD,
    )
    check(
        "...our half is a project in our own namespace",
        str(job.result.local_group) == LOCAL_PROJECT,
        f"-> {job.result.local_group}",
    )

    # The reverse lookup: our accounting knows only our identifier.
    check(
        "an award can be found by our identifier for it",
        store.load_by_local_id(LOCAL_PROJECT).project_id == AWARD,
    )

    print("\n-- what a project name may contain -----------------------------")

    # The operator supplies only the project's own name; `.site` is added for
    # them. These are the rules that name has to satisfy - one component of a
    # ProjectIdentifier - and they are wider than they look: uppercase,
    # underscore and hyphen are all allowed.
    for name in ("myproject1", "MyProject_1", "my-project", "P1", "a" * 64):
        try:
            openportal.ProjectIdentifier(f"{name}.site")
        except OSError as e:  # pragma: no cover - a failure here is the point
            raise AssertionError(f"{name!r} should be a usable project name: {e}")
    check("valid project names are accepted", True, "A-Za-z0-9_- , 1-64 chars")

    for name, why in (
        ("-lead", "leading dash"),
        ("my project", "space"),
        ("my,project", "comma"),
        ("", "empty"),
        ("a" * 65, "too long"),
        ("caf\u00e9", "non-ascii"),
    ):
        try:
            openportal.ProjectIdentifier(f"{name}.site")
            raise AssertionError(f"{name!r} ({why}) should have been rejected")
        except OSError:
            pass
    check("invalid ones are rejected", True, "dash-first, space, comma, empty, >64, non-ascii")

    print("\n-- an award can be moved to a different project -----------------")

    # An award is *attached* to a project, not identical to one, so the operator
    # can change which project holds it. The mapping follows, and the project it
    # leaves behind becomes available again.
    moved = store.load(OFFERING, AWARD)
    approve(moved, "elsewhere.site")
    store.save(moved)

    check(
        "moving the award moves the mapping",
        str(portal_answer_mapping(AWARD)) == f"{AWARD}:elsewhere.site",
        f"-> {portal_answer_mapping(AWARD)}",
    )
    check(
        "...and the award is now found by the new identifier",
        store.load_by_local_id("elsewhere.site").project_id == AWARD,
    )
    check(
        "...while the old one holds nothing",
        store.load_by_local_id(LOCAL_PROJECT) is None,
    )

    # Put it back for the rest of the checks.
    approve(moved, LOCAL_PROJECT, month_start)
    store.save(moved)

    print("\n-- get_award ---------------------------------------------------")

    job = site_portal.answer(make_job(f"get_award {AWARD}"))
    check("get_award returns AwardDetails", type(job.result) is openportal.AwardDetails)
    check(
        "...with members populated (there is no get_users)",
        LEAD in (job.result.members or {}),
        f"-> {list((job.result.members or {}).keys())}",
    )

    print("\n-- both spellings of an instruction reach one handler -----------")

    # An awarding portal sends `create_award`; the agents deliver it as
    # `create_project` today, and the wire vocabulary is moving to the award
    # spellings before 1.0. Either name must land on the same handler, or the day
    # it changes this portal starts answering "unsupported command".
    for spelling in ("create_project", "create_award"):
        job = site_portal.answer(make_job(f"{spelling} {AWARD} {details()}"))
        check(
            f"'{spelling}' is answered by the same handler",
            str(job.result) == f"{AWARD}:{LOCAL_PROJECT}",
            f"-> {job.result}",
        )

    check(
        "...and every award instruction has both spellings",
        all(
            site_portal.HANDLERS.get(f"{verb}_award")
            is site_portal.HANDLERS.get(f"{verb}_project")
            is not None
            for verb in ("create", "update", "remove")
        ),
    )

    print("\n-- update_award for an award we do not hold ---------------------")

    job = site_portal.answer(make_job(f"update_project myaward4.allocator {details()}"))
    check(
        "an update for an unknown award becomes a create",
        type(job.error) is openportal.ManagedProjectPendingError,
    )
    check(
        "...and the award now exists",
        store.load(OFFERING, "myaward4.allocator") is not None,
    )
    store.delete(OFFERING, "myaward4.allocator")

    print("\n-- update_award for one we hold: a member is added --------------")

    # The everyday case: the award exists and is attached, and the allocator has
    # added someone to it. That needs no approval - the award was already
    # approved, and this changes its metadata rather than its attachment - so it
    # answers with the mapping, exactly as a repeated create would.
    both = {LEAD: "Project Lead", MEMBER: "Project Member"}
    job = site_portal.answer(make_job(f"update_project {AWARD} {details(members=both)}"))
    check(
        "an update for a held award answers with the mapping",
        str(job.result) == f"{AWARD}:{LOCAL_PROJECT}",
        f"-> {job.result}",
    )

    held = site_portal.answer(make_job(f"get_award {AWARD}")).result
    check(
        "...and both members are now on the award, with their roles",
        (held.members or {}) == both,
        f"-> {held.members}",
    )
    check(
        "...and the attachment is untouched",
        store.load(OFFERING, AWARD).local_project_id == LOCAL_PROJECT,
    )

    # **The member list is definitive, not a delta.** The awarding portal sends
    # the whole set every time, so somebody who has left simply is not in it -
    # there is no "remove_member". `AwardDetails.merge` replaces `members`
    # wholesale for exactly this reason.
    job = site_portal.answer(
        make_job(f"update_project {AWARD} {details(members={LEAD: 'Project Lead'})}")
    )
    held = site_portal.answer(make_job(f"get_award {AWARD}")).result
    check(
        "a member absent from an update has been removed",
        MEMBER not in (held.members or {}),
        f"-> {list((held.members or {}).keys())}",
    )

    # An update carries the *whole* of AwardDetails, and the awarding portal must
    # always name the right template - on an update exactly as on a create. A
    # missing or unoffered one is refused, and refused *terminally*: the award is
    # recorded as errored rather than retried. Nothing here substitutes the
    # template we happen to hold; getting it right is the caller's obligation.
    no_template = (
        f'{{"name":"My First Award","members":{{"{LEAD}":"Project Lead"}}}}'
    )
    job = site_portal.answer(make_job(f"update_project {AWARD} {no_template}"))
    check(
        "an update with no template is rejected",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )

    print("\n-- a spend profile is carried, not interpreted -----------------")

    # The awarding portal can say how an award should be spent over time: the
    # least to spend, the most that may be spent, or both, from each date. An
    # entry that sets neither ends the controls from its date. This portal does
    # not act on any of it (it claims neither `award_spend_minimums` nor
    # `award_spend_maximums` - see below), but it must not lose it either: the
    # profile is part of the award, and `get_award` hands the award back.
    quarterly = [
        openportal.SpendProfileEntry(datetime.date(2027, 7, 1), maximum="300 NHR"),
        openportal.SpendProfileEntry(datetime.date(2027, 1, 1), "100 NHR", "100 NHR"),
        openportal.SpendProfileEntry(datetime.date(2027, 4, 1), "100 NHR"),
        openportal.SpendProfileEntry(datetime.date(2027, 10, 1)),
    ]
    job = site_portal.answer(
        make_job(f"update_project {AWARD} {details(spend_profile=quarterly)}")
    )
    check("an update carrying a spend profile is accepted", not job.is_error)

    held = site_portal.answer(make_job(f"get_award {AWARD}")).result
    check(
        "...and get_award hands the profile back, in date order",
        [str(e) for e in held.spend_profile or []]
        == [
            "from 2027-01-01: spend exactly 100 NHR",
            "from 2027-04-01: spend at least 100 NHR",
            "from 2027-07-01: spend at most 300 NHR",
            "from 2027-10-01: no spend controls",
        ],
        f"-> {held.spend_profile}",
    )

    # Absent and `[]` are different statements. An update without the field -
    # from a sender that predates it, say - keeps what is held; `[]` removes it.
    site_portal.answer(make_job(f"update_project {AWARD} {details()}"))
    held = site_portal.answer(make_job(f"get_award {AWARD}")).result
    check(
        "an update that does not mention it keeps the profile",
        len(held.spend_profile or []) == 4,
        f"-> {held.spend_profile}",
    )

    site_portal.answer(make_job(f"update_project {AWARD} {details(spend_profile=[])}"))
    held = site_portal.answer(make_job(f"get_award {AWARD}")).result
    check(
        "an update carrying [] removes it",
        held.spend_profile == [],
        f"-> {held.spend_profile}",
    )

    print("\n-- usage: recorded in our namespace, answered in theirs --------")

    # Push figures in the way an operator's parser would - against our own
    # project identifier, which is the only one that accounting knows.
    award = store.load(OFFERING, AWARD)
    set_usage(LOCAL_PROJECT, {a_day_this_month: {LEAD: 12.5}})

    job = site_portal.answer(make_job(f"get_usage_report {AWARD} this_month"))
    check("get_usage_report succeeds", not job.is_error, f"{job.error_message}")
    report = job.result
    check("...returns a ProjectUsageReport", type(report) is openportal.ProjectUsageReport)
    check(
        "...with the pushed figure in it",
        abs(report.total_usage.seconds / 3600 - 12.5) < 0.01,
        f"-> {report.total_usage}",
    )

    # The translation: the caller asked about their award, so the report must be
    # about their award - even though the figures were recorded against ours.
    check(
        "...reported against THEIR project identifier",
        str(report.project) == AWARD,
        f"-> {report.project}",
    )
    check(
        "...with user identifiers rebuilt into their namespace",
        all(str(u).endswith(f".{AWARD}") for u in report.users),
        f"-> {[str(u) for u in report.users]}",
    )
    check(
        "...and the email unchanged, being the same person either way",
        LEAD in report.user_mapping.values(),
        f"-> {list(report.user_mapping.values())}",
    )
    check(
        "...and NOT marked complete, because nobody has said the month is final",
        not report.is_complete,
        f"-> is_complete={report.is_complete}",
    )

    job = site_portal.answer(make_job(f"get_usage_reports award this_month"))
    check("get_usage_reports rolls up to the portal", not job.is_error)
    check("...as a UsageReport", type(job.result) is openportal.UsageReport)

    print("\n-- usernames are unique across the site -------------------------")

    # The site chooses usernames; what the contract needs is that
    # `username.project.portal` names one person. This site makes them unique
    # across the whole site: the first `jsmith@...` keeps `jsmith`, the next
    # `jsmith@...` - another institution - gets `jsmith_1`.
    first = store.username_for("jsmith@ed.ac.uk")
    second = store.username_for("jsmith@cam.ac.uk")
    check("the first jsmith keeps the name", first == "jsmith", first)
    check("...a second jsmith elsewhere gets another", second == "jsmith_1", second)
    check("...and each keeps theirs", store.username_for("jsmith@ed.ac.uk") == first)
    check("...whatever the address's case", store.username_for("JSmith@ED.ac.uk") == first)
    check(
        "a name an identifier cannot hold is made safe",
        store.username_for("j.smith+café@ed.ac.uk") == "j-smith-caf-",
        store.username_for("j.smith+café@ed.ac.uk"),
    )

    # ...and so two members with the same local part are two people in a report
    set_usage(
        LOCAL_PROJECT,
        {a_day_this_month: {"jsmith@ed.ac.uk": 1.0, "jsmith@cam.ac.uk": 2.0}},
    )
    report = site_portal.answer(make_job(f"get_usage_report {AWARD} this_month")).result
    check(
        "a report names both, each mapped to their own address",
        sorted(report.user_mapping.values()) == ["jsmith@cam.ac.uk", "jsmith@ed.ac.uk"]
        and len(report.users) == 2,
        f"-> {report.user_mapping}",
    )
    set_usage(LOCAL_PROJECT, {a_day_this_month: {LEAD: 12.5}})

    print("\n-- is_complete is an operations decision, not a calendar one ----")

    # `is_complete` is the allocator's signal that a month is settled and need
    # not be requested again. It is therefore a claim about the future, and the
    # only people who can make it are the ones who run the accounting - so the
    # example drives it from `final_months`, which an operator sets.
    check(
        "an un-finalised month reports incomplete",
        not site_portal.answer(
            make_job(f"get_usage_report {AWARD} this_month")
        ).result.is_complete,
    )

    award = store.load(OFFERING, AWARD)
    set_final(LOCAL_PROJECT, [this_month_key])

    report = site_portal.answer(
        make_job(f"get_usage_report {AWARD} this_month")
    ).result
    check("...and a finalised one reports complete", report.is_complete)
    check(
        "...with the figures unchanged by the decision",
        abs(report.total_usage.seconds / 3600 - 12.5) < 0.01,
        f"-> {report.total_usage}",
    )

    # Taking the decision back must work, or a late correction could never be
    # collected: the allocator only re-reads a month it has not been told is
    # final.
    set_final(LOCAL_PROJECT, [])
    check(
        "...and un-finalising makes it incomplete again",
        not site_portal.answer(
            make_job(f"get_usage_report {AWARD} this_month")
        ).result.is_complete,
    )

    # The trap this guards. `ProjectUsageReport.is_complete` is "every day I
    # contain is complete", which is vacuously **true** for a report holding no
    # days at all. So a month whose figures have simply not been ingested yet
    # would answer "nothing was used, and that is final" - and the allocator
    # would believe it and never ask again. An explicit incomplete placeholder
    # says the honest thing: nothing so far, ask again.
    empty = openportal.ProjectUsageReport(openportal.ProjectIdentifier(AWARD))
    check(
        "an empty report is vacuously complete - the trap being guarded",
        empty.is_complete,
    )

    set_usage(LOCAL_PROJECT, {})
    report = site_portal.answer(
        make_job(f"get_usage_report {AWARD} this_month")
    ).result
    check("a month with no data at all reports zero", report.total_usage.seconds == 0)
    check(
        "...and is NOT complete, so the allocator asks again",
        not report.is_complete,
        f"-> is_complete={report.is_complete}",
    )

    # ...but a month with no data that the site *has* declared final is
    # complete. "Nothing was used and that is settled" is a legitimate answer,
    # and it is the operator's to give.
    set_final(LOCAL_PROJECT, [this_month_key])
    check(
        "...unless the site declared it final, which is a legitimate answer",
        site_portal.answer(
            make_job(f"get_usage_report {AWARD} this_month")
        ).result.is_complete,
    )

    # A range that does not start on the 1st. `DateRange.months` yields whole
    # calendar months, so the placeholder has to be anchored inside the range
    # that was actually asked about - anchoring it on the month's first day
    # would put it outside, the final `filter` would drop it, and the vacuous
    # "empty means complete" answer would be back.
    set_final(LOCAL_PROJECT, [])
    set_usage(LOCAL_PROJECT, {})
    mid_month = f"{this_month_key}-10:{this_month_key}-20"
    report = site_portal.answer(
        make_job(f"get_usage_report {AWARD} {mid_month}")
    ).result
    check(
        "a partial range with no data is still incomplete",
        not report.is_complete,
        f"-> is_complete={report.is_complete} over {mid_month}",
    )

    # Put the award back the way the rest of the suite expects it.
    set_final(LOCAL_PROJECT, [])
    set_usage(LOCAL_PROJECT, {a_day_this_month: {LEAD: 12.5}})

    print("\n-- a second award, on the other resource ------------------------")

    # The ordinary two-resource case: a different award, on a different
    # resource, mapped to a different project of ours. Nothing about it touches
    # the first, and both are live at once.
    site_portal.answer(
        make_job(f"create_project {AWARD2} {details()}", offering=OTHER_OFFERING)
    )
    second = store.load(OTHER_OFFERING, AWARD2)
    approve(second, LOCAL_PROJECT2, month_start)
    store.save(second)

    job = site_portal.answer(
        make_job(f"get_project_mapping {AWARD2}", offering=OTHER_OFFERING)
    )
    check(
        "the second award maps to its own project",
        str(job.result) == f"{AWARD2}:{LOCAL_PROJECT2}",
        f"-> {job.result}",
    )
    check(
        "...and the first is unaffected",
        str(site_portal.answer(make_job(f"get_project_mapping {AWARD}")).result)
        == f"{AWARD}:{LOCAL_PROJECT}",
    )
    check(
        "each resource lists only its own award",
        [str(m) for m in site_portal.answer(make_job("get_projects allocator")).result]
        == [f"{AWARD}:{LOCAL_PROJECT}"]
        and [
            str(m)
            for m in site_portal.answer(
                make_job("get_projects allocator", offering=OTHER_OFFERING)
            ).result
        ]
        == [f"{AWARD2}:{LOCAL_PROJECT2}"],
    )

    print("\n-- listing awards, and the type a list goes back as -------------")

    # `get_awards` returns `AwardDetails`, not mappings - the two listings have
    # different shapes and are easy to confuse. This one had never been
    # exercised, and it did not work: no `Vec<T>` extraction in the module
    # matched a list of `AwardDetails`, so a non-empty answer failed with
    # "Could not extract result type" and an empty one was typed as
    # `Vec<UserIdentifier>` with nothing able to read `Vec<ProjectDetails>`
    # back. Both halves - writing the type and reading it - are needed.
    job = site_portal.answer(make_job("get_awards allocator"))
    check("get_awards succeeds", not job.is_error, f"{job.error_message}")
    check(
        "...typed as a list of ProjectDetails",
        job.result_type == "Vec<ProjectDetails>",
        f"-> {job.result_type}",
    )
    check(
        "...and reads back as AwardDetails, not mappings",
        all(type(a) is openportal.AwardDetails for a in job.result)
        and [str(a.allocation) for a in job.result] == ["1000 NHR"],
        f"-> {[type(a).__name__ for a in job.result]}",
    )
    check(
        "...scoped to the resource it was asked of",
        len(site_portal.answer(make_job("get_awards allocator")).result) == 1
        and len(
            site_portal.answer(
                make_job("get_awards allocator", offering=OTHER_OFFERING)
            ).result
        )
        == 1,
    )

    # An empty listing still has to be a listing. `ProjectUsageReport` is not
    # the only type where "nothing" and "nothing, and that is final" differ:
    # here the risk is that an empty list is unreadable, or read as the wrong
    # element type. It is typed as whichever `Vec<T>` the module tries first,
    # which is harmless - the reader turns `[]` into an empty list under any of
    # those names - but it must not fail.
    job = site_portal.answer(make_job("get_awards nobody"))
    check("an empty listing succeeds", not job.is_error, f"{job.error_message}")
    check("...and is an empty list", job.result == [], f"-> {job.result!r}")

    print("\n-- the type each answer goes out as -----------------------------")

    # Nothing on the wire objects to a well-formed value under the wrong type
    # name: it deserialises into the wrong thing on the far side, or not at all.
    # A portal's own tests are the only place that gets caught, so this checks
    # the whole table at once. §4 of the specification lists what each
    # instruction must return; these are those types' names as the Rust side
    # registers them, which are not always the Python class name - an
    # `AwardDetails` is a `ProjectDetails`, and a list is `Vec<T>`.
    expected_types = {
        f"get_project_mapping {AWARD}": "ProjectMapping",
        f"get_award {AWARD}": "ProjectDetails",
        "get_awards allocator": "Vec<ProjectDetails>",
        "get_projects allocator": "Vec<ProjectMapping>",
        f"get_usage_report {AWARD} this_month": "ProjectUsageReport",
        "get_usage_reports allocator this_month": "UsageReport",
        f"get_storage_report {AWARD} this_month": "ProjectStorageReport",
        "get_storage_reports allocator": "StorageReport",
        "is_feature_supported award_spend_minimums": "bool",
        f"remove_project {AWARD2}": "ProjectMapping",
    }

    for command, expected in expected_types.items():
        answered = site_portal.answer(make_job(command))
        check(
            f"{command.split()[0]} answers a {expected}",
            not answered.is_error and answered.result_type == expected,
            f"-> {answered.result_type}"
            + (f" ({answered.error_message})" if answered.is_error else ""),
        )

    print("\n-- the same question asked of the wrong resource ----------------")

    # The award lives on cluster1. An awarding portal can perfectly well ask
    # cluster2 about it - same identifier, nothing stops the question - and the
    # honest answer is that nothing was used there, because the project is not
    # there. Empty, not an error: a caller sweeping every offering it knows
    # about should not be failed by the ones that hold nothing.
    job = site_portal.answer(
        make_job(f"get_usage_report {AWARD} this_month", offering=OTHER_OFFERING)
    )
    check("usage from the wrong offering succeeds", not job.is_error, f"{job.error_message}")
    check(
        "...and is empty, because the project is not on that resource",
        job.result.total_usage.seconds == 0,
        f"-> {job.result.total_usage}",
    )
    check(
        "...while the right offering still has the usage",
        site_portal.answer(
            make_job(f"get_usage_report {AWARD} this_month")
        ).result.total_usage.seconds > 0,
    )

    # An award is only visible through the resource it was created on.
    job = site_portal.answer(make_job(f"get_award {AWARD}", offering=OTHER_OFFERING))
    check("get_award from the wrong offering finds nothing", job.is_error, f"-> {job.error}")
    check(
        "...listings are scoped too, so it is absent from the other resource",
        not any(
            str(m).startswith(f"{AWARD}:")
            for m in site_portal.answer(
                make_job("get_projects allocator", offering=OTHER_OFFERING)
            ).result
        ),
    )
    check(
        "...while the right offering lists it",
        any(
            str(m).startswith(f"{AWARD}:")
            for m in site_portal.answer(make_job("get_projects allocator")).result
        ),
    )

    print("\n-- the same name on two resources is two awards -----------------")

    # A stronger case than the two awards above: the *same* name on both
    # resources. `myaward1.allocator` on cluster2 is a different award from
    # `myaward1.allocator` on cluster1, and creating it must not disturb the first.
    job = site_portal.answer(
        make_job(f"create_project {AWARD} {details()}", offering=OTHER_OFFERING)
    )
    check(
        "creating the same name on another resource is a new, pending award",
        type(job.error) is openportal.ManagedProjectPendingError,
    )
    check(
        "...the original is untouched and still approved",
        str(site_portal.answer(make_job(f"get_project_mapping {AWARD}")).result)
        == f"{AWARD}:{LOCAL_PROJECT}",
    )
    check(
        "...and they are stored as two separate awards",
        len([a for a in store.all_awards() if a.project_id == AWARD]) == 2,
    )

    # The two awards must not end up sharing one local project either. This is
    # the same mistake as everywhere else in this section - comparing only the
    # identifier and forgetting the offering - and it is worth a test because it
    # is so easy to write.
    other = store.load(OTHER_OFFERING, AWARD)
    check(
        "the two awards are distinct despite the shared name",
        (other.offering, other.project_id) != (OFFERING, AWARD)
        and other.project_id == AWARD,
    )
    check(
        "...and our identifier for the first is not free to reuse",
        store.load_by_local_id(LOCAL_PROJECT).offering == OFFERING,
    )

    # Removing from one resource leaves the other alone.
    site_portal.answer(make_job(f"remove_project {AWARD}", offering=OTHER_OFFERING))
    check(
        "removing from one resource leaves the other attached",
        store.load(OFFERING, AWARD).is_attached
        and not store.load(OTHER_OFFERING, AWARD).is_attached,
    )
    # And the record survives the removal, because the days it owned still have
    # to be reportable. Deleting it is the tempting mistake - see the
    # remove_award section below.
    check(
        "...and the removed award's record is kept, not deleted",
        store.load(OTHER_OFFERING, AWARD) is not None,
    )
    store.delete(OTHER_OFFERING, AWARD)

    print("\n-- a template this resource does not offer ----------------------")

    # Templates are per-resource: `large` is offered on cluster1 and not on
    # cluster2, because a template selects things that belong to the resource.
    job = site_portal.answer(
        make_job(f"create_project myaward6.allocator {details('large')}", offering=OTHER_OFFERING)
    )
    check(
        "a template offered elsewhere is rejected here",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )
    job = site_portal.answer(make_job(f"create_project myaward6.allocator {details('large')}"))
    check(
        "...and accepted on the resource that offers it",
        type(job.error) is openportal.ManagedProjectPendingError,
    )
    store.delete(OFFERING, "myaward6.allocator")

    print("\n-- an award with no local project yet --------------------------")

    # An unapproved award has no project on our side, so there is nothing for
    # usage to have been recorded against. Empty, for the same reason as the
    # wrong-offering case above: nothing was used, and that is not a failure.
    pending = "myaward3.allocator"
    site_portal.answer(make_job(f"create_project {pending} {details()}"))
    job = site_portal.answer(make_job(f"get_usage_report {pending} this_month"))
    check("usage for an unapproved award is empty, not an error", not job.is_error)
    check("...and reports zero", job.result.total_usage.seconds == 0)
    check(
        "...while the mapping for it is still refused, being pending",
        site_portal.answer(make_job(f"get_project_mapping {pending}")).is_error,
    )
    check(
        "...but get_projects still lists it, as :None",
        any(
            str(m) == f"{pending}:None"
            for m in site_portal.answer(make_job("get_projects allocator")).result
        ),
    )
    store.delete(OFFERING, pending)

    print("\n-- storage: empty beats absent ---------------------------------")

    job = site_portal.answer(make_job(f"get_storage_report {AWARD} this_month"))
    check("get_storage_report succeeds rather than failing", not job.is_error)
    check("...with an empty report", job.result.is_empty())

    print("\n-- what this portal supports -----------------------------------")

    # It carries spend profiles but does not act on them, so it does not claim
    # to support them - and a name it has never heard of is a plain "no", not
    # an error. That is what lets an awarding portal ask about a feature defined
    # after this code was written.
    for feature in ("award_spend_minimums", "award_spend_maximums", "some_future_feature"):
        job = site_portal.answer(make_job(f"is_feature_supported {feature}"))
        check(
            f"'{feature}' is not supported",
            not job.is_error and job.result is False,
            f"-> {job.result!r}",
        )

    job = site_portal.answer(make_job("get_supported_features"))
    check(
        "get_supported_features lists nothing",
        not job.is_error and job.result == [],
        f"-> {job.result!r}",
    )

    # Once a portal does what a name promises, it says so - and both questions
    # answer from the one set, so they cannot disagree.
    supported = site_portal.SUPPORTED_FEATURES
    site_portal.SUPPORTED_FEATURES = frozenset({"award_spend_maximums", "a_feature"})
    try:
        job = site_portal.answer(make_job("is_feature_supported award_spend_maximums"))
        check("a listed feature is supported", job.result is True, f"-> {job.result!r}")

        job = site_portal.answer(make_job("get_supported_features"))
        check(
            "...and appears in the list, which is sorted",
            job.result == ["a_feature", "award_spend_maximums"],
            f"-> {job.result!r}",
        )
        check(
            "...typed as a Vec<String>",
            job.result_type == "Vec<String>",
            f"-> {job.result_type}",
        )
    finally:
        site_portal.SUPPORTED_FEATURES = supported

    # A malformed name never reaches the handler: the instruction does not parse.
    try:
        make_job("is_feature_supported Award_Spend_Maximums")
        raise AssertionError("an uppercase feature name should not parse")
    except OSError:
        pass
    check("a malformed feature name is refused before it arrives", True)

    print("\n-- an instruction we do not implement ---------------------------")

    job = site_portal.answer(make_job(f"get_users {AWARD}"))
    check(
        "get_users is declined, not ignored",
        type(job.error) is openportal.OpenPortalUnsupportedCommandError,
        f"-> {job.error}",
    )
    check("...carrying the unsupported kind", job.error_kind == "unsupported")

    print("\n-- authorisation against forwarded_for -------------------------")

    job = site_portal.answer(
        make_job(f"get_award {AWARD}", forwarded_for=f"allocator.site.{OFFERING}")
    )
    check("a request through an advertised offering is allowed", not job.is_error)

    job = site_portal.answer(
        make_job(f"get_award {AWARD}", forwarded_for="allocator.site.not-ours")
    )
    check(
        "a request through an unknown offering is refused",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )

    print("\n-- an award we have never heard of ------------------------------")

    job = site_portal.answer(make_job("get_award nosuch.allocator"))
    check("an unknown award is an error, not a rejection", job.is_error)
    check(
        "...recovered as the class it was raised as",
        type(job.error) is openportal.OpenPortalError,
        f"-> {type(job.error).__name__}",
    )
    check(
        "...and specifically not terminal",
        not isinstance(job.error, openportal.ManagedProjectPermissionError),
    )

    print("\n-- remove_award ------------------------------------------------")

    # `remove_award` disconnects an award from a project. It does not delete the
    # project, and - the part that is easy to get wrong - it must not delete the
    # usage the award already accrued.
    set_final(LOCAL_PROJECT, [])
    set_usage(LOCAL_PROJECT, {a_day_this_month: {LEAD: 12.5}})

    job = site_portal.answer(make_job(f"remove_project {AWARD}"))
    check("remove_award answers with :None", str(job.result) == f"{AWARD}:None")
    check(
        "...and the award is no longer attached",
        not store.load(OFFERING, AWARD).is_attached,
    )
    check(
        "...but the record survives, because it still owns days",
        store.load(OFFERING, AWARD) is not None,
    )
    check(
        "...and the project is untouched - removal disconnects, it does not delete",
        store.load_project(LOCAL_PROJECT).usage != {},
    )

    # The failure this guards against. If removal had deleted the record, the
    # allocator's next request would get an empty report - and an empty report
    # is vacuously complete, so it would record "nothing was ever used, final"
    # and stop asking. The last days of every award would vanish.
    report = site_portal.answer(
        make_job(f"get_usage_report {AWARD} this_month")
    ).result
    check(
        "a removed award still reports the usage it accrued",
        abs(report.total_usage.seconds / 3600 - 12.5) < 0.01,
        f"-> {report.total_usage}",
    )
    check(
        "...and still says so incompletely, so the figures can still be corrected",
        not report.is_complete,
    )

    # A detached award is still *approved* - that did happen - but has nothing
    # attached, so listings must not try to build a mapping for it. Keying this
    # on the state rather than the attachment fails the whole call, not one row.
    job = site_portal.answer(make_job("get_projects allocator"))
    check("get_projects survives a detached award", not job.is_error, f"{job.error}")
    check(
        "...and reports it as :None",
        any(str(m) == f"{AWARD}:None" for m in job.result),
        f"-> {[str(m) for m in job.result]}",
    )

    # The project is free again, which is what lets an operator attach a
    # different award to it.
    check(
        "the project it left is available again",
        store.load_by_local_id(LOCAL_PROJECT) is None,
    )

    job = site_portal.answer(make_job(f"remove_project {AWARD}"))
    check("removing it twice is not an error", not job.is_error)

    # Re-asserting a removed award puts it back in the pending queue rather than
    # silently re-attaching it. Attaching is an operator's decision.
    job = site_portal.answer(make_job(f"create_project {AWARD} {details()}"))
    check(
        "re-asserting a removed award is pending again, not rejected",
        type(job.error) is openportal.ManagedProjectPendingError,
        f"-> {job.error}",
    )

    print("\n-- which award a day is billed to ------------------------------")

    # The rule (§4.1.2): a project's usage on a given day is billed to the award
    # it was last attached to *on that day*. Set up a handover part-way through
    # the month and check each side of it.
    store.delete(OFFERING, AWARD)
    for stale in store.all_awards():
        store.delete(stale.offering, stale.project_id)

    early = month_start
    handover = month_start + datetime.timedelta(days=10)

    site_portal.answer(make_job(f"create_project {AWARD} {details()}"))
    first = store.load(OFFERING, AWARD)
    approve(first, LOCAL_PROJECT, early)

    set_final(LOCAL_PROJECT, [])
    set_usage(
        LOCAL_PROJECT,
        {
            early.isoformat(): {LEAD: 1.0},
            handover.isoformat(): {LEAD: 2.0},
            (handover + datetime.timedelta(days=1)).isoformat(): {
                LEAD: 4.0
            },
        },
    )

    # Before the handover, everything is the first award's.
    everything = f"{early.isoformat()}:{(handover + datetime.timedelta(days=1)).isoformat()}"
    check(
        "one award is billed every day it is attached for",
        abs(
            site_portal.answer(
                make_job(f"get_usage_report {AWARD} {everything}")
            ).result.total_usage.seconds
            / 3600
            - 7.0
        )
        < 0.01,
    )

    # Now the handover: the first award is removed and a second attached, both
    # on the same day.
    store.detach(OFFERING, AWARD, handover)
    site_portal.answer(make_job(f"create_project {AWARD2} {details()}"))
    second_award = store.load(OFFERING, AWARD2)
    approve(second_award, LOCAL_PROJECT, handover)

    outgoing = site_portal.answer(
        make_job(f"get_usage_report {AWARD} {everything}")
    ).result
    incoming = site_portal.answer(
        make_job(f"get_usage_report {AWARD2} {everything}")
    ).result

    check(
        "the whole handover day goes to the award attached last that day",
        abs(incoming.total_usage.seconds / 3600 - 6.0) < 0.01,
        f"-> {incoming.total_usage} (expected 2.0 + 4.0)",
    )
    check(
        "...and the outgoing award keeps only the days before it",
        abs(outgoing.total_usage.seconds / 3600 - 1.0) < 0.01,
        f"-> {outgoing.total_usage} (expected 1.0)",
    )
    check(
        "...so the project's usage is billed exactly once",
        abs(
            (outgoing.total_usage.seconds + incoming.total_usage.seconds) / 3600 - 7.0
        )
        < 0.01,
    )

    # And with nothing attached, from the first whole day onwards nothing is
    # billed to anybody.
    store.detach(OFFERING, AWARD2, handover)
    unbilled = site_portal.answer(
        make_job(f"get_usage_report {AWARD2} {everything}")
    ).result
    check(
        "a detached award keeps the day it was detached on",
        abs(unbilled.total_usage.seconds / 3600 - 2.0) < 0.01,
        f"-> {unbilled.total_usage} (expected the handover day only)",
    )
    check(
        "...and the day after it belongs to nobody",
        site_portal.owner_of_day(
            store.awards_for_local_project(LOCAL_PROJECT),
            LOCAL_PROJECT,
            handover + datetime.timedelta(days=1),
        )
        is None,
    )

    for stale in store.all_awards():
        store.delete(stale.offering, stale.project_id)

    print("\n-- the allocation decides the unit usage is reported in ---------")

    # An award allocated in GPU hours, on the resource with an agreed factor of
    # four. What we hold is node hours; what the awarding portal must be told is
    # GPU hours, and one node hour is four of those.
    gpu_award = "myaward3.allocator"
    site_portal.answer(
        make_job(f"create_project {gpu_award} {details(allocation='5000 GPUHR')}")
    )
    held = store.load(OFFERING, gpu_award)
    approve(held, "myproject3.site", month_start)
    store.save(held)
    set_usage("myproject3.site", {a_day_this_month: {LEAD: 12.5}})

    report = site_portal.answer(
        make_job(f"get_usage_report {gpu_award} this_month")
    ).result
    check(
        "12.5 node hours are reported as 50 GPU hours",
        abs(report.total().value - 50.0) < 0.001,
        f"-> {report.total()}",
    )
    check(
        "...and the report says it is in GPU hours",
        report.unit == openportal.UsageUnit("GPUHR"),
        f"-> {report.unit!r}",
    )
    check(
        "...which prints as such",
        f"{report.total():.1f}" == "50.0 GPUHR",
        f"-> {report.total():.1f}",
    )

    # An award of nothing is not an award. There is no amount to provision
    # against and - since the allocation is what names the unit - no way to say
    # what any usage reported for it would mean. All three spellings of "none"
    # are refused, terminally: the awarding portal has to send an amount.
    for missing in (
        '{"name":"My First Award","template":"standard"}',
        '{"name":"My First Award","template":"standard","allocation":null}',
        '{"name":"My First Award","template":"standard","allocation":"No allocation"}',
        '{"name":"My First Award","template":"standard","allocation":"0 GPUHR"}',
    ):
        job = site_portal.answer(make_job(f"create_project myaward4.allocator {missing}"))
        check(
            f"an award of nothing is rejected ({missing[46:70]}...)",
            type(job.error) is openportal.ManagedProjectRejectedError,
            f"-> {job.error}",
        )

    check(
        "...and none of them was recorded",
        store.load(OFFERING, "myaward4.allocator") is None,
    )

    # **The refusal, and why there is no safe default.** A resource with nothing
    # agreed cannot hold an award in the awarding portal's units. Guessing 1.0
    # would report a quarter of this award's usage; guessing 0 would report none;
    # both are well-formed numbers an awarding portal would believe. So the award
    # is refused when it arrives, terminally, because what is missing is an
    # agreement between two organisations rather than anything a retry supplies.
    site_portal.add_offering("cluster8", ["standard"])
    job = site_portal.answer(
        make_job(
            f"create_project myaward5.allocator {details(allocation='5000 GPUHR')}",
            offering="cluster8",
        )
    )
    check(
        "an award in a unit with no agreed conversion is rejected",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )
    check(
        "...and was not recorded",
        store.load("cluster8", "myaward5.allocator") is None,
    )
    site_portal.remove_offering("cluster8")

    # The same award on `cluster2`, where two of their GPU hours is one of ours,
    # is answerable - and answered at that factor rather than cluster1's four.
    site_portal.answer(
        make_job(
            f"create_project myaward5.allocator {details(allocation='5000 GPUHR')}",
            offering=OTHER_OFFERING,
        )
    )
    held = store.load(OTHER_OFFERING, "myaward5.allocator")
    approve(held, "myproject5.site", month_start)
    store.save(held)
    set_usage("myproject5.site", {a_day_this_month: {LEAD: 12.5}})
    report = site_portal.answer(
        make_job(f"get_usage_report myaward5.allocator this_month", offering=OTHER_OFFERING)
    ).result
    check(
        "the same usage on another resource converts at that resource's factor",
        abs(report.total().value - 25.0) < 0.001,
        f"-> {report.total()} at 2 to 1, against 50 at 4 to 1",
    )

    # A unit nobody has agreed gets the same answer, for the same reason - and
    # the units are just names, so this is any name at all rather than a fixed
    # list. Agree a factor for it and it becomes answerable, which is what will
    # happen the day an allocation arrives in cloud credits.
    job = site_portal.answer(
        make_job(f"create_project myaward6.allocator {details(allocation='5000 CREDITS')}")
    )
    check(
        "an award in a unit nobody agreed is rejected too",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )

    site_portal.add_offering(OFFERING, ["standard", "large"], conversions={"CREDITS": 0.5})
    site_portal.answer(
        make_job(f"create_project myaward6.allocator {details(allocation='5000 CREDITS')}")
    )
    held = store.load(OFFERING, "myaward6.allocator")
    approve(held, "myproject6.site", month_start)
    store.save(held)
    set_usage("myproject6.site", {a_day_this_month: {LEAD: 12.5}})
    report = site_portal.answer(
        make_job(f"get_usage_report myaward6.allocator this_month")
    ).result
    check(
        "...and answerable once a factor is agreed, whatever the unit is called",
        abs(report.total().value - 6.25) < 0.001,
        f"-> {report.total()} for 12.5 of ours at 0.5",
    )
    check(
        "...in a unit of our own agreeing, which the report states in full",
        report.unit == openportal.UsageUnit("credits", counts_per_unit=1_000_000),
        f"-> {report.unit!r}",
    )
    check(
        "the same factor values the award in our own units",
        abs(site_portal.to_site_units(OFFERING, openportal.Allocation.from_string("5000 CREDITS")) - 10000.0) < 0.001,
        "-> 5000 theirs = 10000 ours at 0.5",
    )
    site_portal.add_offering(OFFERING, ["standard", "large"], conversions=AGREED)

    # An award in the site's own unit needs nothing agreed at all.
    site_portal.add_offering("cluster9", ["standard"])
    job = site_portal.answer(
        make_job(
            f"create_project myaward7.allocator {details(allocation='100 NHR')}",
            offering="cluster9",
        )
    )
    check(
        "an award in the site's own unit needs no agreement",
        type(job.error) is openportal.ManagedProjectPendingError,
        f"-> {job.error}",
    )
    job = site_portal.answer(
        make_job(
            f"create_project myaward8.allocator {details(allocation='100 GPUHR')}",
            offering="cluster9",
        )
    )
    check(
        "...but any other unit is refused until one is agreed",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )
    site_portal.remove_offering("cluster9")

    for stale in store.all_awards():
        if stale.project_id != AWARD:
            store.delete(stale.offering, stale.project_id)

    print("\n-- withdrawing a resource --------------------------------------")

    # A resource can be retired. What that ends is its *reachability*: requests
    # for it are refused, because the virtual agent behind it is withdrawn too.
    site_portal.add_offering("cluster3", ["standard"])
    job = site_portal.answer(make_job(f"create_project temp.allocator {details()}", offering="cluster3"))
    check(
        "an award can be made on a newly added resource",
        type(job.error) is openportal.ManagedProjectPendingError,
        f"-> {job.error}",
    )

    check("removing it reports what went", site_portal.remove_offering("cluster3") is not None)
    check("removing it again reports nothing", site_portal.remove_offering("cluster3") is None)

    job = site_portal.answer(make_job("get_award temp.allocator", offering="cluster3"))
    check(
        "a request through a withdrawn resource is refused",
        type(job.error) is openportal.ManagedProjectRejectedError,
        f"-> {job.error}",
    )

    # ...and what it does *not* end is the record. Those days still have to be
    # reportable if the resource comes back (§4.1.2).
    check(
        "the awards on it are kept, not deleted",
        store.load("cluster3", "temp.allocator") is not None,
    )
    store.delete("cluster3", "temp.allocator")

    print("\n-- every job gets an answer ------------------------------------")

    # The structural guarantee: even a handler that blows up unexpectedly
    # produces an errored job rather than silence.
    broken = dict(site_portal.HANDLERS)
    site_portal.HANDLERS["get_award"] = lambda job: 1 / 0
    logging.disable(logging.CRITICAL)  # the traceback below is deliberate
    try:
        job = site_portal.answer(make_job("get_award anything.award"))
        check("an unexpected exception still answers", job.is_error)
        check("...as an OpenPortalError", isinstance(job.error, openportal.OpenPortalError))
    finally:
        logging.disable(logging.NOTSET)
        site_portal.HANDLERS.clear()
        site_portal.HANDLERS.update(broken)

    print("\nall checks passed\n")


if __name__ == "__main__":
    run()

# Changelog

## 0.10.0

0.10.0: postings through ERP's ledger operations (accounting 0.4.4), ERP's code no longer compiled in; every operation
classified for agents. Needs ERP 0.44.0 or later. Package `assets` 0.6.1, `assets_ops` 0.2.1 and the Equipment
Maintenance connector 0.2.1; no schema change, no data to move.

- **Postings through ERP's ledger operations.** Capitalization, value adjustments, capitalized repairs, disposals and
  transfers between companies post and reverse through `accounting.company.post_entry` and `reverse_entries`, each
  entry once under Assets's own key; ERP merges and rounds the lines as before, so no figure changes. A reversal is
  asked once per company the document posted in. ERP's refusals (a closed period, an account it does not take) reach
  the person in ERP's words.
- **Every operation classified for agents.** Each entity and action says what an agent's change of it moves and
  decides: postings, disposals, transfers, accounts and safety lockouts are a person's decision.

## 0.9.0

Needs the same platform as 0.8.0. Package `assets` 0.6.0 (new fields, two new child tables `AssetPurchase` and
`AssetRepairLabour`, no data to move), `assets_ops` 0.2.0 and the Equipment Maintenance connector 0.2.0. Interface
rebuilt with Ferrum-Frontend 54efefb.

- **A split after a value change.** A grouped asset is split whatever changed its value before: the part carries its
  share of the capitalized repairs and value adjustments as a figure of its own (Carried at a Split, and a finance
  book's own on its row), the asset it left the same amount negative, so the two add up to exactly what the one was
  in every book. A repair or adjustment shared out that way cannot be cancelled any more.
- **Disposal of some units in one step.** A disposal names how many units leave; submitting it splits them off and
  disposes of that part in the same transaction. A sale goes through its invoice as before.
- **Transfer to another company.** A disposal of type Transfer closes the asset in one company at its net book value
  and continues it in another company of the same currency, both entries in one transaction against a transfer
  account in each: no gain or loss, each finance book with its own value, the plan going on over the periods left.
  The new asset is made with the caller's own rights in the receiving company. Cancelling undoes both sides.
- **One asset from several invoices.** A purchase invoice line can add its cost to an asset that exists (Add to
  Asset): to a draft its first invoice made, moved out of capital work in progress in one entry when the asset is
  submitted, or to an asset in service, booked by the invoice to the asset's own account and spread over the periods
  left. Cancelling the invoice takes it back, unless the asset was split since.
- **Labour and downtime on a repair.** Technicians' hours at a rate, costed to the cent and part of what a
  capitalized repair adds (also in the register); the hours an asset was down. A maintenance request opens its
  repair (Open a Repair). Technicians' addresses are found by a personal-data request and kept as cost records.
- **The asset page** records usage, asks how many units of a grouped asset leave, and transfers an asset to another
  company; a Units column shows usage in the schedule. Names of slices 0.6 to 0.9 in Arabic and Hindi
  (machine-made, to be reviewed by native speakers).
- **One path for people and agents.** Edit Details, Create Sales Invoice, Create Asset Accounts and Split Asset carry
  their contracts; locking equipment out, returning it to service and marking a request repaired are declared
  operations (Lock Out on a device, Return to Service, Mark Repaired), and the maintenance routes run them through
  the gate.
- **Reports keep to what the caller may read.** A report refuses to group or filter by a field the caller cannot
  read and leaves out its columns.

## 0.8.0

Needs the same platform as 0.7.0. Package `assets` 0.5.0: two new tables (`DepreciationTable` and its rows) and new
fields; no data to move. New add-on `assets-us` 0.1.0 (package `assets_us`, data only).

- **Depreciation by a table.** A Depreciation Table record gives the percent of what is depreciable for each year of
  life; its percents total 100 and its years run 1, 2, 3 … without a gap. An asset, a category or a finance book can
  depreciate by Table: the percents are copied onto the asset while it is a draft (an edited table moves no
  submitted plan), the life is the table's number of years, periods must be yearly, and the table carries its own
  convention. Asset Managers keep tables; Asset Users and Accounts Managers read them.
- **The United States' half-year tables as records.** The add-on `assets-us` seeds the six tables of IRS
  Publication 946 (2025), Appendix A, Table A-1, each percent with its source beside it, read on 18 November 2026.
  It is installable once the platform lists `US_TABLES_MANIFEST` beside the app's manifest.

## 0.7.0

Needs the same platform as 0.6.0. Package `assets` 0.4.0: new fields, no new table, no data to move.

- **Sum of Years Digits.** An asset, a category or a finance book can depreciate each year by its share of the
  digits of the years left (5, 4, 3, 2, 1 of 15 over five years), with the start conventions, and re-planned by the
  digits left after a value change. A life that is not whole years is refused.
- **Units of Production.** An asset worn by use (Total Estimated Units, Unit of Use) plans nothing ahead. The new
  operation `assets.asset.record_usage` (Record Usage, `write` on Asset) sets the units used in a period ending on
  a day up to today: each book that depreciates by use gets one unbooked row of what is left to depreciate times the
  units over the units left, so the last usage takes the plan exactly to salvage. A repeat replaces the period's row,
  0 units takes it back, a booked period is refused. A value adjustment rescales the planned rows, which keep their
  units; a split divides the estimate and each row's units.

## 0.6.0

Needs the same platform as 0.5.0. Package `assets` 0.3.0: one new field, no new table, no data to move.

- **Mid-Month and Half Year conventions.** A category, an asset or a finance book (new field Depreciation Start
  Convention, empty: the asset's) can count the first period as half a month or half a year, whatever the day the
  asset came into use; the rest comes in one extra period at the end. The period an asset is disposed of in is
  counted the same way, so a half-year asset sold in June is depreciated for half that year, not for its days.
  Half Year is refused on periods that are not whole years.
- **The register counts a repair's parts.** A capitalized repair's parts were in the asset's cost but not in the
  fixed asset register's, so the register did not tie to the ledger.
- **A split leaves each plan exact.** Each schedule row was divided on its own, so the two assets' plans drifted
  from what was left to depreciate by up to half a cent a row: one ended above salvage for ever, the other below
  it. The last unbooked row of each, in each book, now takes the difference; a split that would leave it below
  zero is refused.

## 0.5.0

Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free).

- **Upkeep is one workspace's.** `maintenance(k, tenant)` books the depreciation due, opens the maintenance tasks due and reads meters and condition rules for the workspace the platform hands it; the lists of workspaces are the platform's.

No database or interface change.

## 0.4.1

Needs the same platform as 0.4.0. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- The two routes to the screens apps no longer have (`apps/:app/settings`, `x/:app/:page`) are gone.
- The page starts through the frontend's `mountApp`; the
  interface lint has no baseline file any more.

## 0.4.0

Needs the same platform as 0.3.18. No database or interface change.

**A cancelled disposal reads one shape of what it removed.** Cancelling a disposal puts back the schedule rows it
removed, from its `schedule_snapshot`. A snapshot written before finance books kept their own depreciation was a bare
list of the asset's rows, and was still read as such. Every disposal writes `{schedule, books}` and no installation
holds the older shape, so only that is read.

## 0.3.18

Rebuilt with Ferrum-Frontend 9e7190c, the design system as tuned after the landed build was reviewed. The left menu's icons are chosen so that none repeats on more than three rows and each fits its row; their drawings load beside the first page instead of inside it, so the page starts lighter; a row that scrolls sideways fades at the edge where there is more, in every browser and with reduced motion; a printed record leaves out empty fields and keeps its totals with the table; menus and popovers sit inside the page's landmarks for assistive technology; a selection bar folds what does not fit into More on a narrow screen. Nothing else changes.

## 0.3.17

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. The home's figures and every meter use the kit's Stat and Progress in place of the app's own copies.

## 0.3.16

The reports it defines in code (their titles and parameters) have names in Arabic and Hindi too, with its models' and manifest's (400 each in ui/src/locales/names). Translated by the model, to be reviewed by native speakers.

## 0.3.15

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (397 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (324 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.3.14

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (288 words each in ui/src/locales, translated by the model and to be reviewed by native speakers).

## 0.3.13

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there.

## 0.3.12

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (253 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.3.11

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (186 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.3.10

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else. Its own screens' margins, paddings, borders, alignment and insets go by the line's start and end, so they mirror right to left as the kit's do; what it places by coordinates (boards, timelines, charts, handles) stays as it was.

## 0.3.9

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.3.8

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.3.7

Rebuilt with Ferrum-Frontend 6cfda39: an action's dialog says every refusal, the errors on what the action made (another record's rows) among them, and an action with parameters and a confirmation asks once.

## 0.3.6

Rebuilt with Ferrum-Frontend b39fffb: its pages show times on a person's own clock when they chose one on their Account page, while today and due dates stay on the workspace's day.

## 0.3.5

Rebuilt with Ferrum-Frontend d350579: its pages show times on the workspace's clock, naming the zone when it is not the browser's, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.3.4

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.3.3

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.3.2

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.3.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## Assets 0.3.0: finance books keep their own values; repairs use parts; grouped assets split

What finance books are mostly for: an asset depreciated one way for IFRS and another for tax
(FERRUM-ASSETS-002).

- An asset lists the finance books that depreciate it their own way, each with its method, number of
  depreciations, frequency, rate and salvage value (and, for an existing asset, what it had already
  depreciated); what a book leaves empty is the asset's. Each gets a schedule of its own, generated
  like the asset's and booked by the same upkeep.
- The asset's own depreciation is in every book, as an entry without a book always is. In a book
  that keeps its own, each such entry is taken out again and the book's own is booked instead, so
  the book shows its depreciation alone. Every entry is a journal entry of its book.
- A value adjustment can change one book alone (an impairment under IFRS, say): its entry is that
  book's and only that book's remaining depreciation is re-planned.
- A sale or scrap depreciates every book up to its date; each book's own entry clears what it
  depreciated (or adjusted) beyond the common books into its gain or loss, and the disposal records
  each book's net book value and gain. Cancelling it undoes all of that.
- The fixed asset register and the depreciation schedule take a finance book and show its values
  for the assets it depreciates its own way, and the common values for the rest.

Repairs:

- A capitalized repair can add to the asset's useful life, in months that make whole depreciation
  periods for the asset and for each finance book that keeps its own; the rest of each schedule is
  re-planned over the longer life.
- A repair lists the parts it used. They leave stock in one material issue on its completion date,
  booked to the repair's expense account, and their value is part of the repair's cost (capitalized
  with it, when it is). Cancelling the repair puts the parts back and takes the year away again.

A grouped asset (ten chairs on one line, say) can be split: Split Asset takes some of its units into
an asset of their own, with their share of its cost, salvage value, opening depreciation and every
schedule row in every book; the asset keeps what rounding leaves. Depreciation booked before the
split stays booked by the entries that booked it, which the two assets share, so neither undoes it
(neither is cancelled, nor disposed of on a day before it). An asset whose value a repair or an
adjustment changed is not split.

The asset's single Finance Book field, a label, is gone: an asset is in every book, and in the books
it lists with values of their own. Needs ERP 0.6.0 or later.

## Assets 0.2.1: finance books are accounting's

ERP 0.6.0 keeps finance books for parallel accounting, as entries of their own in each book. Assets'
own Finance Book, a label until now, is that one: Assets no longer defines it, the field name and the
records stay as they were, and an asset names a book as before. Install it with ERP 0.6.0 or later:
the two define the book together otherwise, and a server holding both would not start.

## Assets Operations 0.1.0

A connector between Assets and Operations, for maintaining equipment that is also on the floor: meters
read from devices, condition rules that raise requests, failure codes, calibration records, and
lockout with a separate return to service, because repaired does not mean safe to run. A lockout here
is a record, not a physical lock. Run against simulated equipment only.

## 0.2.0

- Assets has an interface of its own, at /assets/. Its overview shows what the company owns and what it is
  worth (by category or by place, as of any date), the depreciation due month by month, the maintenance
  coming up, and what needs a person: depreciation that could not be booked, assets past their return
  date, not found at the last check, due to be verified, out of order, or with a warranty ending. Every
  figure opens the list or report behind it.
- An asset has a page of its own: where it is, who has it, what it is worth, a chart of its value over
  time (booked solid, planned dashed, a period that could not be booked in red with the reason), every
  period of its schedule, its maintenance, and its whole history on one timeline. Moving it, handing it
  out, taking it back, logging maintenance, reporting a fault, revaluing, selling, scrapping and
  verifying are one step from the page.
- Verify a room: pick a place, scan or type tags and serial numbers (or tick things off by hand) and each
  one is checked in the register at once. What the register expects there and has not seen is listed,
  what turns up in the wrong room can be moved with a tap, and the rest can be marked as not found.
- Assets carry a serial number, manufacturer, model, warranty end and end of life, which stay editable
  after the asset is submitted (Edit Details), and the list search finds an asset by serial number.
- Physical verification: a new document, Asset Verification, records that someone saw an asset (or looked
  and could not find it). An asset category can say how often its assets are verified, and the asset
  carries when it was last verified, what was found and when the next check is due.
- Handing an asset out can say when it is due back. The asset carries the date until it is taken back or
  handed on, and the movement history report shows it.
- A sold, scrapped or cancelled asset is due nothing: its return and next verification dates clear, and
  come back if the disposal is cancelled.
- Personal data: a person's request now reaches assets in their custody and maintenance logs assigned
  to them, and an erasure takes their name off them. It also reaches who verified an asset.

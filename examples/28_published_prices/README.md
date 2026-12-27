# Published Prices

A day's prices arrive as one document, and the record takes all of them or none.

## The scenario

Power is priced by the half-hour, and a market publishes the prices for a whole day together. There are 48 of them, or 46 or 50 on the two days a year when the clocks change. Later the publisher may correct a few. A business that bills at those prices must hold a whole day or no day, and must be able to say which document each price came from.

What this governs: a document with one bad row changes nothing, a short day is refused even though every row in it is right, and a correction leaves the old price on the record beside the new one.

## The programme

[`published_prices.morph`](published_prices.morph) teaches the domain and the reasoning at each construct.

| Claims | |
| --- | --- |
| `Publisher(publisher)` | Who may publish. |
| `DayLength(day, slots)` | How many slots the day has, from the calendar. Append only. |
| `Document(document, day, publisher)` | A document taken into the record. Append only. |
| `DocumentPrice(document, slot, price)` | The price a document gave a slot, whether or not it was news. One for each slot. Append only. |
| `Published(day)` | The day's first full set of prices is in. Append only. |
| `SlotPrice(day, slot, revision, price, document)` | What a document said of one slot. Append only. |
| `PriceInForce(day, slot, revision, price)` | The latest price of a slot. It moves when a correction lands. |
| `DayAverage(day, price)` | A view: the average of the prices in force. |

| Rules | |
| --- | --- |
| `a_published_day_is_whole` | As many slots have a price as the day has slots. |
| `a_published_day_has_a_length` | No day is published before its length is known. |
| `a_document_gives_a_price` | No document is taken without a price in it. |
| `the_price_in_force_was_published` | The price in force is one that a document gave. |

| Acts | |
| --- | --- |
| `publish(document, day, prices)` | The day's first document, whole. |
| `correct(document, day, prices)` | New prices for some slots, or the whole day again, in a document not taken before. |

## The rows

```text
transformation publish(document, day, prices: Collection(slot: Decimal, price: Decimal[GBP])):
    for (slot, price) in prices:
```

The declaration names each field and its kind, and it is what a caller sends:

```json
{"document": "epex-1", "day": "2026-10-25", "prices": [{"slot": "1", "price": "60"}, {"slot": "2", "price": "55"}]}
```

The generated Python client has a class for it, so a wrong field name is a type error before anything is sent:

```python
PublishRequest("epex-1", day, [PublishPricesItem(slot=Decimal(1), price=Decimal(60))])
```

**A refusal says which row.** `slot_is_in_the_day` fails with `slot`, `price` and the row's `index`, counted from 0 as in the JSON. A rule about the rows together, such as `a_published_day_is_whole`, names no row, because no one row is at fault.

**A row cannot see an earlier row of its own act.** Every row is judged against the record as it stood when the act began. So two prices for one slot in one document are refused, even when one of them is the price in force. Two documents would make two revisions.

**A document is taken once.** A copy of an old correction that arrives after a newer one is refused by `document_is_new`, so it cannot put the old price back. A document with no rows is refused too: it says nothing, and taking it would use up its name. A new document may restore an old price.

This does not cover an older document that arrives for the first time after a newer one. Documents count in the order they arrive, so its prices take over. To refuse it, the document would have to carry the publisher's own number or time of issue, and these do not.

**The order of the rows** changes neither whether the act is admitted nor the claims it leaves. It does decide which of several bad rows is reported, and the log keeps the order that was sent.

**A message can arrive late.** `PriceCorrected` tells other systems of a new price. A failed delivery is retried, so the message for 61 can arrive after the one for 62. It carries the slot's `revision`, and a receiver keeps the highest it has seen:

```sql
INSERT INTO held (day, slot, revision, price) VALUES ($1, $2, $3, $4)
ON CONFLICT (day, slot) DO UPDATE
SET revision = excluded.revision, price = excluded.price
WHERE held.revision < excluded.revision
```

A receiver that kept the last message to arrive would end on 61. The comparison and the write are one statement, because two workers can handle two messages for one slot at the same moment. If each compared first and wrote afterwards, the older could still be written last.

## Run it

```sh
cargo test -p morpholog-examples --test published_prices
cargo test -p morpholog-postgres --test published_prices
```

## Not covered

Where a day's length comes from: `morpholog generate local-days` computes it from the time zone database. A publisher's name tied to one database login, which [residue classes](../22_residue_classes/) shows. What was billed on a price that has since changed, which [gas day cash-out](../27_gas_day_cash_out/) follows.

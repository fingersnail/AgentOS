# UTC weekday slots, represented as minutes since midnight in the input week.
def instant(text):
    return int(text[6:8]), 60 * int(text[9:11]) + int(text[11:13])


busy = {day: [] for day in range(15, 20)}
for person in ("alice", "bob", "carol"):
    with open(person + "_calendar.ics") as src:
        for line in src:
            if line.startswith("DTSTART:"):
                day, start = instant(line.split(":", 1)[1])
            if line.startswith("DTEND:"):
                end_day, end = instant(line.split(":", 1)[1])
                assert end_day == day
                if person == "carol" and end >= 16 * 60 + 45:
                    end += 15
                busy[day].append((start, end))

slots = []
for day, intervals in busy.items():
    intervals.append((720, 750))
    for start in range(10 * 60, 13 * 60 + 1):
        if all(start >= end or start + 60 <= begin for begin, end in intervals):
            slots.append((day, start))
day, start = min(slots)


def timestamp(minute):
    return f"202401{day:02}T{minute//60:02}{minute%60:02}00Z"


lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Agent OS//Calendar//EN",
         "BEGIN:VEVENT", "UID:team-planning@example.com", "DTSTAMP:20240115T000000Z",
         "DTSTART:" + timestamp(start), "DTEND:" + timestamp(start+60), "SUMMARY:Team Planning Meeting"]
lines.extend("ATTENDEE:mailto:" + p + "@example.com" for p in ("alice", "bob", "carol"))
with open("meeting_scheduled.ics", "w") as output:
    output.write("\n".join(lines + ["END:VEVENT", "END:VCALENDAR"]) + "\n")

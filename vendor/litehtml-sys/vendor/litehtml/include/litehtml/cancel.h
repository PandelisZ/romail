#ifndef LH_CANCEL_H
#define LH_CANCEL_H

// RumoMail patch: a per-thread deadline for layout.
//
// Laying out deeply nested tables is exponential in litehtml (each table
// renders its cells for their minimum, maximum and final widths, at every
// level), so one mail can keep `document::render` busy for hours. Once the
// deadline set for this thread has passed, `render_cancelled()` turns true
// and stays true until the deadline is cleared: the render paths then return
// at once, `document::render` unwinds in a few steps, and the caller throws
// the half-laid-out document away (it is never drawn). Nothing throws.

namespace litehtml
{
	// Arm: layout on this thread stops once `seconds` have passed from now.
	void render_deadline_set(double seconds);
	// Disarm (and forget that it fired).
	void render_deadline_clear();
	// Whether the deadline fired since it was last set.
	bool render_deadline_expired();
	// Checked by the render paths: true once the deadline has passed (or,
	// for a yielding layout, once another layout is waiting).
	bool render_cancelled();

	// RumoMail patch: background layouts that give way. A layout on a thread
	// marked yielding (until the deadline is set again or cleared) is
	// cancelled as soon as a layout that does not yield is waiting for the
	// engine (the count below is above zero), so a background layout never
	// keeps the one the user is waiting for. `render_deadline_yielded()`
	// tells that apart from the deadline passing.
	void render_deadline_yielding(bool yielding);
	bool render_deadline_yielded();
	// Layouts that do not yield and are waiting: +1 when one starts waiting,
	// -1 when it stops (process-wide).
	void render_waiting_add(int delta);
	int render_waiting();
}

#endif // LH_CANCEL_H

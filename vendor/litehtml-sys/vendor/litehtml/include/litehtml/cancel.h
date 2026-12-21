#ifndef LH_CANCEL_H
#define LH_CANCEL_H

// Romail patch: a per-thread deadline for layout.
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
	// Checked by the render paths: true once the deadline has passed.
	bool render_cancelled();
}

#endif // LH_CANCEL_H

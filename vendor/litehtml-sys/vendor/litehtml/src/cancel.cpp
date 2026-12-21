// Romail patch: see include/litehtml/cancel.h.

#include "cancel.h"
#include <chrono>

namespace litehtml
{

namespace
{
	struct render_deadline
	{
		bool armed = false;
		bool expired = false;
		std::chrono::steady_clock::time_point at;
	};

	thread_local render_deadline deadline;
}

void render_deadline_set(double seconds)
{
	if (!(seconds > 0)) seconds = 0;
	// Past a day is "no deadline" in practice (and keeps the duration finite).
	if (seconds > 86400) seconds = 86400;
	deadline.armed = true;
	deadline.expired = false;
	deadline.at = std::chrono::steady_clock::now() +
		std::chrono::duration_cast<std::chrono::steady_clock::duration>(std::chrono::duration<double>(seconds));
}

void render_deadline_clear()
{
	deadline = render_deadline();
}

bool render_deadline_expired()
{
	return deadline.expired;
}

bool render_cancelled()
{
	if (!deadline.armed) return false;
	if (deadline.expired) return true;
	if (std::chrono::steady_clock::now() >= deadline.at)
	{
		deadline.expired = true;
	}
	return deadline.expired;
}

} // namespace litehtml

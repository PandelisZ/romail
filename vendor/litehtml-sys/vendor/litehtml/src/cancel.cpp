// RumoMail patch: see include/litehtml/cancel.h.

#include "cancel.h"
#include <atomic>
#include <chrono>

namespace litehtml
{

namespace
{
	struct render_deadline
	{
		bool armed = false;
		bool expired = false;
		bool yielding = false;
		bool yielded = false;
		std::chrono::steady_clock::time_point at;
	};

	thread_local render_deadline deadline;
	std::atomic<int> waiting{0};
}

void render_deadline_set(double seconds)
{
	if (!(seconds > 0)) seconds = 0;
	// Past a day is "no deadline" in practice (and keeps the duration finite).
	if (seconds > 86400) seconds = 86400;
	deadline.armed = true;
	deadline.expired = false;
	deadline.yielding = false;
	deadline.yielded = false;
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
	if (deadline.yielding && waiting.load(std::memory_order_relaxed) > 0)
	{
		deadline.expired = true;
		deadline.yielded = true;
		return true;
	}
	if (std::chrono::steady_clock::now() >= deadline.at)
	{
		deadline.expired = true;
	}
	return deadline.expired;
}

void render_deadline_yielding(bool yielding)
{
	deadline.yielding = yielding;
}

bool render_deadline_yielded()
{
	return deadline.yielded;
}

void render_waiting_add(int delta)
{
	waiting.fetch_add(delta, std::memory_order_relaxed);
}

int render_waiting()
{
	return waiting.load(std::memory_order_relaxed);
}

} // namespace litehtml

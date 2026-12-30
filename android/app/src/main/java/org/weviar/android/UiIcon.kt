package org.weviar.android

import android.graphics.Canvas
import android.graphics.ColorFilter
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.RectF
import android.graphics.drawable.Drawable

/** Small stroke icons share the desktop visual vocabulary without a runtime UI dependency. */
internal class UiIcon(private val name: String, color: Int) : Drawable() {
    private val ink = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        this.color = color
        style = Paint.Style.STROKE
        strokeWidth = 1.7f
        strokeCap = Paint.Cap.ROUND
        strokeJoin = Paint.Join.ROUND
    }

    override fun draw(canvas: Canvas) {
        canvas.save()
        canvas.translate(bounds.left.toFloat(), bounds.top.toFloat())
        canvas.scale(bounds.width() / 24f, bounds.height() / 24f)
        fun line(vararg xy: Float) {
            val path = Path()
            path.moveTo(xy[0], xy[1])
            for (i in 2 until xy.size step 2) path.lineTo(xy[i], xy[i + 1])
            canvas.drawPath(path, ink)
        }
        fun rect(l: Float, t: Float, r: Float, b: Float, radius: Float = 2f) = canvas.drawRoundRect(RectF(l, t, r, b), radius, radius, ink)
        fun circle(x: Float, y: Float, r: Float) = canvas.drawCircle(x, y, r, ink)
        when (name) {
            "phone", "control" -> { rect(6f, 2.5f, 18f, 21.5f); line(10f, 18.5f, 14f, 18.5f) }
            "computer", "device" -> { rect(3f, 4f, 21f, 16f); line(12f, 16f, 12f, 20f); line(8f, 20f, 16f, 20f) }
            "storage" -> { rect(3f, 3f, 21f, 10f); rect(3f, 14f, 21f, 21f); circle(17f, 6.5f, .5f); circle(17f, 17.5f, .5f) }
            "album" -> { rect(3f, 4f, 21f, 20f); circle(9f, 9f, 2f); line(4f, 18f, 10f, 13f, 13f, 16f, 17f, 11f, 21f, 16f) }
            "camera" -> { rect(2f, 6f, 22f, 20f); circle(12f, 13f, 4f); line(8f, 6f, 10f, 3f, 14f, 3f, 16f, 6f) }
            "audio" -> { line(9f, 17f, 9f, 6f, 20f, 3f, 20f, 15f); circle(6f, 17f, 3f); circle(17f, 15f, 3f) }
            "text" -> { line(4f, 8f, 4f, 5f, 20f, 5f, 20f, 8f); line(12f, 5f, 12f, 20f); line(8f, 20f, 16f, 20f) }
            "tasks" -> { for (y in listOf(6f, 12f, 18f)) { circle(4.5f, y, 1.2f); line(9f, y, if (y == 18f) 15f else 20f, y) } }
            "exchange" -> { line(3f, 7f, 20f, 7f, 16f, 3f); line(21f, 17f, 4f, 17f, 8f, 21f) }
            "settings" -> { line(4f, 6f, 20f, 6f); line(4f, 12f, 20f, 12f); line(4f, 18f, 20f, 18f); rect(7f, 3f, 10f, 9f, 1f); rect(14f, 9f, 17f, 15f, 1f); rect(7f, 15f, 10f, 21f, 1f) }
            "refresh" -> { canvas.drawArc(RectF(4f, 4f, 20f, 20f), 35f, 285f, false, ink); line(15f, 3f, 20f, 3f, 20f, 8f) }
            "back" -> { line(20f, 12f, 4f, 12f, 10f, 6f); line(4f, 12f, 10f, 18f) }
            "chevron", "arrow" -> line(9f, 5f, 16f, 12f, 9f, 19f)
            "folder" -> { line(3f, 8f, 3f, 4f, 9f, 4f, 12f, 7f, 21f, 7f, 21f, 20f, 3f, 20f, 3f, 8f); line(3f, 10f, 21f, 10f) }
            "file" -> { line(13f, 3f, 5f, 3f, 5f, 21f, 19f, 21f, 19f, 9f, 13f, 3f, 13f, 9f, 19f, 9f); line(8f, 13f, 15f, 13f); line(8f, 17f, 13f, 17f) }
            "image" -> { rect(3f, 3f, 21f, 21f); circle(8f, 8f, 1.5f); line(3f, 18f, 10f, 11f, 15f, 16f, 18f, 13f, 21f, 16f) }
            "video" -> { rect(3f, 5f, 16f, 19f); line(16f, 10f, 21f, 7f, 21f, 17f, 16f, 14f) }
            "music" -> { line(9f, 18f, 9f, 5f, 20f, 3f, 20f, 16f); canvas.drawOval(RectF(3f, 16f, 9f, 21f), ink); canvas.drawOval(RectF(14f, 14f, 20f, 19f), ink) }
            "link" -> { canvas.save(); canvas.rotate(-40f, 12f, 12f); rect(2f, 8f, 13f, 16f, 4f); rect(11f, 8f, 22f, 16f, 4f); canvas.restore() }
            "bell" -> { canvas.drawArc(RectF(6f, 3f, 18f, 15f), 180f, 180f, false, ink); line(6f, 9f, 6f, 15f, 3f, 18f, 21f, 18f, 18f, 15f, 18f, 9f); canvas.drawArc(RectF(9f, 18f, 15f, 22f), 0f, 180f, false, ink) }
            "battery" -> { rect(2f, 6f, 20f, 18f); line(22f, 10f, 22f, 14f); line(6f, 10f, 6f, 14f); line(10f, 10f, 10f, 14f) }
            "shield" -> { line(12f, 2f, 21f, 6f, 20f, 14f, 17f, 19f, 12f, 22f, 7f, 19f, 4f, 14f, 3f, 6f, 12f, 2f); line(8f, 11f, 11f, 14f, 16f, 9f) }
            "check" -> line(4f, 12f, 9f, 17f, 20f, 6f)
            "close" -> { line(6f, 6f, 18f, 18f); line(6f, 18f, 18f, 6f) }
            "pause" -> { line(8f, 5f, 8f, 19f); line(16f, 5f, 16f, 19f) }
            "play" -> line(8f, 4f, 20f, 12f, 8f, 20f, 8f, 4f)
            "copy" -> { rect(8f, 8f, 21f, 21f); line(16f, 8f, 16f, 3f, 3f, 3f, 3f, 16f, 8f, 16f) }
            "add" -> { line(12f, 4f, 12f, 20f); line(4f, 12f, 20f, 12f) }
            "more" -> { circle(5f, 12f, 1f); circle(12f, 12f, 1f); circle(19f, 12f, 1f) }
            "sessions" -> { line(3f, 4f, 21f, 4f, 21f, 16f, 11f, 16f, 6f, 21f, 6f, 16f, 3f, 16f, 3f, 4f); line(8f, 8f, 16f, 8f); line(8f, 12f, 13f, 12f) }
            "terminal" -> { rect(2.5f, 4f, 21.5f, 20f); line(7f, 9f, 10f, 12f, 7f, 15f); line(12.5f, 15.5f, 17f, 15.5f) }
            "project" -> { rect(3f, 7f, 21f, 20f); line(9f, 7f, 9f, 4f, 15f, 4f, 15f, 7f); line(3f, 13f, 21f, 13f) }
            "branch" -> { circle(6f, 5f, 2f); circle(6f, 19f, 2f); circle(18f, 8f, 2f); line(6f, 7f, 6f, 17f); line(18f, 10f, 17f, 13f, 6f, 15f) }
            "search" -> { circle(10.5f, 10.5f, 6.5f); line(15.5f, 15.5f, 21f, 21f) }
            "filter" -> { line(3f, 6f, 21f, 6f); line(6f, 12f, 18f, 12f); line(10f, 18f, 14f, 18f) }
            "stop" -> rect(6f, 6f, 18f, 18f)
            "send" -> { line(12f, 20f, 12f, 4f, 5f, 11f); line(12f, 4f, 19f, 11f) }
            "edit" -> { line(4f, 20f, 4f, 16f, 16f, 4f, 20f, 8f, 8f, 20f, 4f, 20f); line(13f, 7f, 17f, 11f) }
            "tool" -> { circle(16f, 8f, 4.5f); line(13f, 11f, 4f, 20f); line(16f, 8f, 20f, 4f) }
            "log" -> { line(4f, 5f, 20f, 5f); line(4f, 10f, 20f, 10f); line(4f, 15f, 14f, 15f); line(4f, 20f, 17f, 20f) }
            "cloud" -> line(7f, 18f, 4f, 17f, 3f, 14f, 5f, 11f, 8f, 10.5f, 10f, 7f, 14f, 6f, 17f, 8f, 17.5f, 11f, 20f, 12f, 21f, 15f, 19f, 18f, 7f, 18f)
            "power" -> { canvas.drawArc(RectF(4f, 5f, 20f, 21f), -55f, 290f, false, ink); line(12f, 2.5f, 12f, 11f) }
            "assistant", "activity" -> line(2f, 12f, 6f, 12f, 9f, 4f, 14f, 20f, 17f, 12f, 22f, 12f)
            "globe" -> { circle(12f, 12f, 9f); canvas.drawOval(RectF(8f, 3f, 16f, 21f), ink); line(3f, 12f, 21f, 12f) }
            "palette" -> { circle(12f, 12f, 9f); circle(8f, 8f, 1f); circle(15f, 7f, 1f); circle(7f, 14f, 1f); circle(15f, 15f, 2f) }
            "trash" -> { line(3f, 6f, 21f, 6f); line(9f, 6f, 9f, 3f, 15f, 3f, 15f, 6f); line(5f, 6f, 6f, 21f, 18f, 21f, 19f, 6f); line(10f, 10f, 10f, 17f); line(14f, 10f, 14f, 17f) }
            "download" -> { line(12f, 3f, 12f, 16f, 7f, 11f); line(12f, 16f, 17f, 11f); line(3f, 16f, 3f, 21f, 21f, 21f, 21f, 16f) }
            "upload" -> { line(12f, 17f, 12f, 3f, 7f, 8f); line(12f, 3f, 17f, 8f); line(3f, 16f, 3f, 21f, 21f, 21f, 21f, 16f) }
            "clock" -> { circle(12f, 12f, 9f); line(12f, 6f, 12f, 12f, 16f, 14f) }
            else -> { circle(12f, 12f, 9f); circle(12f, 7.5f, .5f); line(12f, 11f, 12f, 17f) }
        }
        canvas.restore()
    }

    override fun setAlpha(alpha: Int) { ink.alpha = alpha; invalidateSelf() }
    override fun setColorFilter(colorFilter: ColorFilter?) { ink.colorFilter = colorFilter; invalidateSelf() }
    @Deprecated("Drawable opacity is not used")
    override fun getOpacity(): Int = PixelFormat.TRANSLUCENT
}

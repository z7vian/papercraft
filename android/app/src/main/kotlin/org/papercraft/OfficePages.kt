package org.papercraft

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import org.papercraft.core.OfficeDoc
import org.papercraft.core.OfficeFamily
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger

/** Word, Excel and PowerPoint files (old binary ones too), drawn by the Rust core. */
class OfficePages private constructor(private val doc: OfficeDoc, log: OpenLog?) : Pages {
    override val pageCount = doc.pageCount()?.toInt()
    private val names = doc.pageNames()

    // The core draws at a scale, not a width. Slides say their width up front; other pages are mostly one width, so the
    // last page's size sets the next scale, starting from a guess.
    @Volatile private var naturalWidth = doc.pageWidth() ?: 800f
    @Volatile private var firstPageLog = log

    // Page texts read once for find, until about TEXT_CACHE_CHARS are kept; later pages are read again by each search.
    // A cancelled search may still be reading one while the next search starts.
    private val texts = ConcurrentHashMap<Int, String>()
    private val cachedChars = AtomicInteger()

    override fun title(index: Int): String? = names.getOrNull(index)

    override suspend fun render(index: Int, width: Int): Bitmap? = withContext(Dispatchers.IO) {
        val log = if (index == 0) firstPageLog?.also { firstPageLog = null } else null
        val scale = (width / naturalWidth).coerceIn(0.25f, 4f)
        val png = doc.renderPage(index.toUInt(), scale) ?: return@withContext null
        log?.step("page 0 drawn by the core, ${png.size / 1024} KB PNG")
        val bitmap = BitmapFactory.decodeByteArray(png, 0, png.size) ?: error("This page looks damaged.")
        log?.step("page 0 decoded, ${bitmap.width}x${bitmap.height} px for $width px")
        naturalWidth = bitmap.width / scale
        bitmap
    }

    /** The pages holding a case-insensitive match of [query], one hit per page; stops between pages once cancelled. */
    // Limit: hits name pages only, with no boxes; the core's page drawing would have to report where each run of text lands to lift it.
    override suspend fun find(query: String, limit: Int): List<PageHit> = withContext(Dispatchers.IO) {
        val hits = ArrayList<PageHit>()
        var index = 0
        // Documents learn their page count while drawing, so read pages until the core says there are no more.
        while (pageCount == null || index < pageCount) {
            ensureActive()
            val text = texts[index] ?: (doc.pageText(index.toUInt()) ?: break).also {
                if (cachedChars.get() < TEXT_CACHE_CHARS) { cachedChars.addAndGet(it.length); texts[index] = it }
            }
            if (text.contains(query, ignoreCase = true)) {
                hits += PageHit(index, emptyList())
                if (hits.size >= limit) break
            }
            index++
        }
        hits
    }

    override fun closeLater() = doc.close()

    companion object {
        /** About 8 MB of UTF-16 text. */
        private const val TEXT_CACHE_CHARS = 4_000_000

        /** Blocking: reads and parses the whole file. */
        fun open(context: Context, file: DocFile): OfficePages {
            val family = when (categoryOf(file.ext)) {
                Category.Docs -> OfficeFamily.DOCUMENT
                Category.Slides -> OfficeFamily.PRESENTATION
                Category.Sheets -> OfficeFamily.SPREADSHEET
                else -> error("Papercraft can't open .${file.ext} files as office files.")
            }
            val log = OpenLog.of(context, file)
            val bytes = context.readBytes(file)
            log?.step("read ${bytes.size / 1024} KB")
            val doc = OfficeDoc.open(bytes, family)
            log?.step("opened by the core (the first open also loads the native library)")
            return OfficePages(doc, log)
        }
    }
}

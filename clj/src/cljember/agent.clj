(ns cljember.agent
  "JVM-side helpers that the cljember CLI evaluates over nREPL.

  Uses only clojure.core, clojure.string, and clojure.test, so it loads into any JVM Clojure
  project. Functions ending in `-json` return a JSON document as a string."
  (:require [clojure.string :as str]
            [clojure.test :as t]))

(defn- json-str [^String s]
  (let [sb (StringBuilder. (+ 2 (.length s)))]
    (.append sb \")
    (dotimes [i (.length s)]
      (let [c (.charAt s i)]
        (case c
          \" (.append sb "\\\"")
          \\ (.append sb "\\\\")
          \newline (.append sb "\\n")
          \return (.append sb "\\r")
          \tab (.append sb "\\t")
          (if (< (int c) 32)
            (.append sb (format "\\u%04x" (int c)))
            (.append sb c)))))
    (.append sb \")
    (str sb)))

(defn json
  "Encode nil, booleans, integers, strings, keywords, symbols, maps, and sequential collections
  as JSON. Map keys are written by name."
  [x]
  (cond
    (nil? x) "null"
    (string? x) (json-str x)
    (instance? Boolean x) (str x)
    (integer? x) (str x)
    (keyword? x) (json-str (name x))
    (map? x) (str "{"
                  (str/join "," (map (fn [[k v]]
                                       (str (json-str (if (keyword? k) (name k) (str k)))
                                            ":"
                                            (json v)))
                                     x))
                  "}")
    (coll? x) (str "[" (str/join "," (map json x)) "]")
    :else (json-str (str x))))

(defn truncate
  "Cut `s` to at most `max-chars` characters, marking the cut."
  [^String s max-chars]
  (if (> (count s) max-chars)
    (str (subs s 0 max-chars) "\n... [truncated]")
    s))

(defn- format-one [^Throwable e]
  (let [cls (.getName (class e))
        msg (.getMessage e)
        data (when (instance? clojure.lang.IExceptionInfo e) (ex-data e))
        src (:clojure.error/source data)
        line (:clojure.error/line data)
        col (:clojure.error/column data)
        loc (when (and src line (not (and msg (.contains ^String msg (str src ":" line)))))
              (str " (" src ":" line (when col (str ":" col)) ")"))
        extra (when (map? data)
                (not-empty
                 (into {}
                       (remove (fn [[k _]]
                                 (and (keyword? k) (= "clojure.error" (namespace k)))))
                       data)))
        extra-str (when extra
                    (binding [*print-length* 10
                              *print-level* 4]
                      (let [s (pr-str extra)]
                        (str "\n  ex-data: "
                             (if (> (count s) 512) (str (subs s 0 512) "...") s)))))]
    (str cls (when msg (str ": " msg)) loc extra-str)))

(defn format-throwable
  "Render `t` and its cause chain (class, message, source location, bounded ex-data)."
  [^Throwable t max-chars]
  (let [sb (StringBuilder.)]
    (loop [cur t
           depth 0
           seen []]
      (when (and cur (< depth 10) (not-any? #(identical? cur %) seen))
        (when (pos? depth) (.append sb "\nCaused by: "))
        (.append sb ^String (format-one cur))
        (recur (.getCause cur) (inc depth) (conj seen cur))))
    (truncate (str sb) max-chars)))

(defn require-fresh!
  "Require `sym` unless its namespace exists. A failed `require` leaves the lib registered in
  `*loaded-libs*` without a namespace; such phantom libs are purged first so the fixed source
  loads again."
  [sym]
  (when-not (find-ns sym)
    (dosync
     (alter @#'clojure.core/*loaded-libs*
            (fn [libs] (into (sorted-set) (filter find-ns) libs))))
    (require sym)))

(defn ensure-ns-json
  "Load the namespace `sym` when it is not loaded yet."
  [sym max-chars]
  (try
    (require-fresh! sym)
    (json {:ok true})
    (catch Throwable e
      (json {:ok false :error (format-throwable e max-chars)}))))

(defn- verdict [counters]
  (assoc counters
         :status (if (and (zero? (:fail counters 0)) (zero? (:error counters 0)))
                   "ok"
                   "failed")))

(defn- exception-result [t max-chars]
  {:test 0 :pass 0 :fail 0 :error 1 :status "exception"
   :exception (format-throwable t max-chars)})

(defn- summarize [res captured max-chars]
  (let [out (str captured)
        out (if-let [ex (:exception res)]
              (if (seq out) (str out "\n" ex) ex)
              out)]
    {:status (:status res)
     :test (:test res 0)
     :pass (:pass res 0)
     :fail (:fail res 0)
     :error (:error res 0)
     :output (truncate out max-chars)}))

(defn run-test-ns
  "Run every test of namespace `tns` with an isolated `clojure.test/*test-out*`. Print limits
  are left untouched so tests calling `pr-str` see their usual output."
  [tns max-chars]
  (let [sw (java.io.StringWriter.)
        res (try
              (require-fresh! tns)
              (binding [t/*test-out* sw]
                (verdict (t/run-tests tns)))
              (catch Throwable e
                (exception-result e max-chars)))]
    (summarize res sw max-chars)))

(defn run-test-ns-json [tns max-chars]
  (json (run-test-ns tns max-chars)))

(defn run-test-vars-json
  "Run the test vars `syms` of namespace `tns` (fixtures included)."
  [tns syms max-chars]
  (let [sw (java.io.StringWriter.)
        res (try
              (require-fresh! tns)
              (let [missing (remove resolve syms)]
                (when (seq missing)
                  (throw (ex-info (str "No such test var(s): " (str/join ", " missing)) {})))
                (binding [t/*test-out* sw
                          t/*report-counters* (ref t/*initial-report-counters*)]
                  (t/do-report {:type :begin-test-ns :ns (the-ns tns)})
                  (t/test-vars (map resolve syms))
                  (let [counters @t/*report-counters*]
                    (t/do-report (assoc counters :type :summary))
                    (verdict counters))))
              (catch Throwable e
                (exception-result e max-chars)))]
    (json (summarize res sw max-chars))))

(defn run-test-nses-parallel-json
  "Run the namespaces `nss` on a fixed pool of `threads` daemon threads. Namespaces are loaded
  serially first; each one gets `timeout-ms` from the moment its task starts and reports status
  `timeout` when it exceeds it. Results keep the order of `nss`."
  [nss threads timeout-ms max-chars]
  (let [no-output (java.io.StringWriter.)
        load-errs (into {}
                        (keep (fn [tns]
                                (when-not (find-ns tns)
                                  (try
                                    (require-fresh! tns)
                                    nil
                                    (catch Throwable e
                                      [tns (summarize (exception-result e max-chars)
                                                      no-output
                                                      max-chars)])))))
                        nss)
        base (java.util.concurrent.Executors/defaultThreadFactory)
        factory (reify java.util.concurrent.ThreadFactory
                  (newThread [_ r]
                    (doto (.newThread base r) (.setDaemon true))))
        ^java.util.concurrent.ExecutorService pool
        (java.util.concurrent.Executors/newFixedThreadPool (int threads) factory)
        now-ms (fn [] (quot (System/nanoTime) 1000000))]
    (try
      (let [futs (mapv (fn [tns]
                         (let [started (atom nil)
                               task (bound-fn []
                                      (reset! started (now-ms))
                                      (or (get load-errs tns) (run-test-ns tns max-chars)))]
                           [tns started (.submit pool ^java.util.concurrent.Callable task)]))
                       nss)]
        (try
          (json
           (mapv (fn [[tns started ^java.util.concurrent.Future f]]
                   (try
                     (let [rem-ms (if-let [s @started]
                                    (max 1 (- timeout-ms (- (now-ms) s)))
                                    timeout-ms)]
                       (.get f (long rem-ms) java.util.concurrent.TimeUnit/MILLISECONDS))
                     (catch java.util.concurrent.TimeoutException _
                       (.cancel f true)
                       {:status "timeout" :test 0 :pass 0 :fail 0 :error 1
                        :output (str "Test namespace `" tns "` timed out after "
                                     timeout-ms " ms.")})
                     (catch Throwable e
                       (.cancel f true)
                       (summarize (exception-result e max-chars) no-output max-chars))))
                 futs))
          (finally
            (doseq [[_ _ ^java.util.concurrent.Future f] futs]
              (.cancel f true)))))
      (finally
        (.shutdownNow pool)))))

(defn- ns-source-file? [ns-sym v]
  (let [f (:file (meta v))
        base (-> (str ns-sym) (str/replace "." "/") (str/replace "-" "_"))]
    (and (string? f)
         (or (.endsWith ^String f (str base ".clj"))
             (.endsWith ^String f (str base ".cljc"))))))

(defn- raw-root [^clojure.lang.Var v]
  (when (.hasRoot v) (.getRawRoot v)))

(defn- require-reload! [ns-sym]
  (let [before (some-> (find-ns ns-sym) ns-interns)]
    (try
      (require ns-sym :reload)
      (catch Throwable e
        ;; A failed def can intern a var before the compiler installs its file metadata.
        (when-let [n (find-ns ns-sym)]
          (doseq [[s ^clojure.lang.Var v] (ns-interns n)
                  :when (and (not (contains? before s))
                             (not (.hasRoot v))
                             (nil? (:file (meta v))))]
            (ns-unmap n s)))
        (throw e)))))

(defn reload-ns!
  "Reload `ns-sym` and remove vars that its source no longer defines.

  `defs` lists the names the source defines at the top level (nil skips the sweep). Before the
  reload, every interned var that came from the namespace's own file and is not in `defs` is
  marked. `def` replaces var metadata, so a var still marked after the reload, still interned,
  and still holding the same root was not defined by the reload: it is unmapped. The namespace
  is then reloaded once more, so code that still refers to a removed var fails to compile and
  vars created without `def` are restored. Returns the removed names."
  [ns-sym defs]
  (let [n (find-ns ns-sym)]
    (if (or (nil? n) (nil? defs))
      (do (require-reload! ns-sym) [])
      (let [source-names (set defs)
            candidates (into {}
                             (filter (fn [[s v]]
                                       (and (not (contains? source-names s))
                                            (ns-source-file? ns-sym v))))
                             (ns-interns n))
            roots (into {} (map (fn [[s v]] [s (raw-root v)])) candidates)
            _ (doseq [v (vals candidates)]
                (alter-meta! v assoc ::stale true))
            stale (try
                    (require-reload! ns-sym)
                    (let [now (ns-interns (the-ns ns-sym))]
                      (vec (for [[s v] candidates
                                 :when (and (::stale (meta v))
                                            (identical? (get now s) v)
                                            (identical? (raw-root v) (get roots s)))]
                             s)))
                    (finally
                      (doseq [v (vals candidates)]
                        (alter-meta! v dissoc ::stale))))]
        (when (seq stale)
          (doseq [s stale]
            (ns-unmap (the-ns ns-sym) s))
          (require-reload! ns-sym))
        (mapv str stale)))))

(defn- apply-cleanup! [{ns-sym :ns :keys [unmap remove-methods]}]
  (when-let [n (find-ns ns-sym)]
    (doseq [s unmap]
      (ns-unmap n s))
    (doseq [[sym dispatch] remove-methods]
      (try
        (binding [*ns* n]
          (when-let [m (resolve sym)]
            (when (and (var? m) (instance? clojure.lang.MultiFn @m))
              (remove-method @m (eval (read-string {:read-cond :allow :features #{:clj}}
                                                   dispatch))))))
        (catch Throwable _ nil)))))

(defn reload-json
  "Apply a reload plan:

  - `:removed`  namespaces to remove
  - `:cleanup`  `{:ns sym :unmap [sym ...] :remove-methods [[multifn-sym \"dispatch\"] ...]}`
  - `:broken`   `[label path]` files loaded with `load-file` to surface their reader error
  - `:order`    `{:ns sym :force bool :defs [sym ...]}` in dependency order; a namespace is
                reloaded when forced or already loaded

  Reports the completed prefix, the swept vars, and on failure the item being processed."
  [{:keys [removed cleanup broken order]} max-chars]
  (let [cur (volatile! nil)
        done-rm (volatile! [])
        done-rl (volatile! [])
        swept (volatile! [])
        ordered (set (map :ns order))
        cleanup-by-ns (into {} (map (juxt :ns identity)) cleanup)]
    (try
      (doseq [ns-sym removed]
        (vreset! cur ns-sym)
        (when (find-ns ns-sym) (remove-ns ns-sym))
        (vswap! done-rm conj (str ns-sym)))
      (doseq [c cleanup
              :when (not (contains? ordered (:ns c)))]
        (apply-cleanup! c))
      (doseq [[label path] broken]
        (vreset! cur label)
        (load-file path))
      (doseq [{ns-sym :ns :keys [force defs]} order]
        (vreset! cur ns-sym)
        (some-> (get cleanup-by-ns ns-sym) apply-cleanup!)
        (when (or force (find-ns ns-sym))
          (let [gone (reload-ns! ns-sym defs)]
            (vswap! swept into (map #(str ns-sym "/" %)) gone))
          (vswap! done-rl conj (str ns-sym))))
      (json {:ok true :removed @done-rm :reloaded @done-rl :swept @swept})
      (catch Throwable e
        (json {:ok false
               :removed @done-rm
               :reloaded @done-rl
               :swept @swept
               :current (some-> @cur str)
               :error (format-throwable e max-chars)})))))

(def ^:const exception-prefix "__CLJEMBER_EX__\n")

(defn eval-code
  "Read and evaluate every form of `code` in the current namespace. Returns the `pr-str` of the
  last value under the given print limits, or `exception-prefix` followed by the stack trace."
  [code print-length print-level]
  (try
    (let [rdr (clojure.lang.LineNumberingPushbackReader. (java.io.StringReader. code))
          eof (Object.)]
      (loop [last-v nil]
        (let [form (read {:eof eof :read-cond :allow :features #{:clj}} rdr)]
          (if (identical? form eof)
            (binding [*print-length* print-length
                      *print-level* print-level]
              (pr-str last-v))
            (recur (eval form))))))
    (catch Throwable e
      (let [sw (java.io.StringWriter.)
            pw (java.io.PrintWriter. sw)]
        (.printStackTrace e pw)
        (.flush pw)
        (str exception-prefix sw)))))

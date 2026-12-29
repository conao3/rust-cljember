(ns cljember.agent-test
  (:require [cljember.agent :as agent]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing]]))

(deftest json-encodes-scalars-collections-and-escapes
  (is (= "null" (agent/json nil)))
  (is (= "true" (agent/json true)))
  (is (= "42" (agent/json 42)))
  (is (= "\"a\\\"b\\\\c\\nd\\te\"" (agent/json "a\"b\\c\nd\te")))
  (is (= "\"\\u001b[31m\"" (agent/json "\u001b[31m")))
  (is (= "[1,\"x\",null]" (agent/json [1 "x" nil])))
  (is (= "{\"ok\":true,\"ns\":\"my.app\"}" (agent/json (array-map :ok true :ns 'my.app)))))

(deftest truncate-marks-the-cut
  (is (= "abc" (agent/truncate "abc" 3)))
  (is (= "ab\n... [truncated]" (agent/truncate "abc" 2))))

(deftest format-throwable-renders-cause-chain-and-ex-data
  (let [cause (IllegalStateException. "inner")
        text (agent/format-throwable (ex-info "outer" {:k 1} cause) 10000)]
    (is (str/includes? text "clojure.lang.ExceptionInfo: outer"))
    (is (str/includes? text "ex-data: {:k 1}"))
    (is (str/includes? text "Caused by: java.lang.IllegalStateException: inner"))))

(deftest eval-code-returns-last-value-or-prefixed-trace
  (is (= "3" (agent/eval-code "(def scratch 1) (+ scratch 2)" 25 7)))
  (is (= "(0 1 ...)" (agent/eval-code "(range 10)" 2 7)))
  (is (= ":jvm" (agent/eval-code "#?(:clj :jvm :cljs :js)" 25 7)))
  (let [failed (agent/eval-code "(throw (ex-info \"boom\" {}))" 25 7)]
    (is (str/starts-with? failed agent/exception-prefix))
    (is (str/includes? failed "boom"))))

(deftest reload-ns-sweeps-only-vars-the-reload-did-not-define
  (testing "a var from the namespace file that the source no longer defines is marked stale"
    (let [ns-sym 'cljember.agent-sweep-fixture
          file "cljember/agent_sweep_fixture.clj"]
      (binding [*ns* *ns*]
        (load-string (str "(ns " ns-sym ")")))
      (binding [*ns* (the-ns ns-sym)
                *file* file]
        (eval '(def kept 1))
        (eval '(def removed 2))
        (eval '(defonce state (atom 0))))
      (is (= #{'kept 'removed 'state} (set (keys (ns-interns ns-sym)))))
      (with-redefs [require (fn [& _]
                              (binding [*ns* (the-ns ns-sym)
                                        *file* file]
                                (eval '(def kept 1))
                                (eval '(defonce state (atom 0)))))]
        (is (= ["removed"] (agent/reload-ns! ns-sym ['kept 'state]))))
      (is (= #{'kept 'state} (set (keys (ns-interns ns-sym)))))
      (is (nil? (::agent/stale (meta (ns-resolve ns-sym 'kept)))))
      (remove-ns ns-sym))))

(deftest failed-reload-removes-only-new-unbound-vars
  (let [n (create-ns 'cljember.failed-reload-fixture)
        existing (intern n 'existing)]
    (try
      (with-redefs [require (fn [& _]
                              (intern n 'broken)
                              (throw (ex-info "Compilation failed" {})))]
        (is (thrown? clojure.lang.ExceptionInfo (agent/reload-ns! (ns-name n) ['broken]))))
      (is (= {'existing existing} (ns-interns n)))
      (finally (remove-ns (ns-name n))))))

(deftest reload-json-reports-completed-prefix-and-failure
  (let [ok (agent/reload-json '{:removed [cljember.agent-never-loaded]
                                :cleanup []
                                :broken []
                                :order [{:ns cljember.agent-not-loaded :force false :defs []}]}
                              1000)]
    (is (= "{\"ok\":true,\"removed\":[\"cljember.agent-never-loaded\"],\"reloaded\":[],\"swept\":[]}"
           ok)))
  (let [failed (agent/reload-json '{:removed []
                                    :cleanup []
                                    :broken []
                                    :order [{:ns cljember.agent-missing-on-classpath
                                             :force true
                                             :defs nil}]}
                                  1000)]
    (is (str/includes? failed "\"ok\":false"))
    (is (str/includes? failed "\"current\":\"cljember.agent-missing-on-classpath\""))
    (is (str/includes? failed "FileNotFoundException"))))

(deftest run-test-ns-reports-counts-and-load-failures
  (let [missing (agent/run-test-ns 'cljember.agent-missing-test-ns 1000)]
    (is (= "exception" (:status missing)))
    (is (= 1 (:error missing)))
    (is (str/includes? (:output missing) "FileNotFoundException"))))
